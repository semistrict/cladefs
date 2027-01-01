// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Distributed Peer WAL (`f = 1`, `storage` v12 / `bucket layout` v44, `docs/design/peer-wal.md`):
//! - gRPC server handlers (`PeerWalStream`, `PeerWalCheck`, `PeerWalFenceAndRead`, `PeerWalDrop`)
//!   backed by [`local_cell::peer_wal::PeerWalStore`].
//! - [`GrpcPeerWalClient`] and [`GrpcPeerWalStream`] implementing `local_cell::peer_wal` over the
//!   daemon's pooled mTLS HTTP/2 peer channels (`crate::peers`).
//! - Background orphan self-drainer (`spawn_orphan_drainer`) ensuring a crashed writer's replica
//!   on this backup peer is uploaded to object storage and cleaned up even if no replacement host
//!   takes the cell immediately (and immediately upon `SIGTERM` controlled shutdown).

use crate::Daemon;
use crate::peers::{self, proto};
use bucket_cell::layout::{CellId, WalId, WalPeer, is_valid_wal_uuid};
use cladefs_core::bucket::peers::{Region, admits_site};
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream, StreamExt as _};
use local_cell::peer_wal::{
    DrainReceiver, PeerWalClient, PeerWalError, PeerWalStore, PeerWalStream, RecoveryLimit,
    ReplicaRecord, ReplicaRecords, ReplicaSession, drain_channel,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Request, Response, Status, Streaming};

/// Server-to-client stream type for `PeerWalStream`.
pub(crate) type PeerWalServerStream = ReceiverStream<Result<proto::PeerWalServerMsg, Status>>;
/// Server-to-client stream type for `PeerWalFenceAndRead`: what is read as the taker takes it.
pub(crate) type PeerWalChunkStream = BoxStream<'static, Result<proto::PeerWalRecordChunk, Status>>;

/// How long an abruptly disconnected replica waits before orphan self-drain checks `<C>head`
/// during normal operation: long enough that transient network blips or failover uploads never
/// fence a live writer (review #1540 #6489).
const ORPHAN_GRACE: Duration = Duration::from_secs(60);
/// Minimum disconnect grace enforced during `SIGTERM` controlled backup drain so a live writer
/// briefly reconnecting or finishing a handoff is not fenced immediately (review #1540 #6489).
const DRAIN_ORPHAN_GRACE: Duration = Duration::from_secs(2);
/// Poll interval for the background orphan self-drainer between wakeups.
const ORPHAN_POLL: Duration = Duration::from_secs(2);
/// Outbound channel capacity per active `PeerWalStream`.
const STREAM_CHANNEL_CAP: usize = 64;
/// Unary Peer WAL RPC deadline (`Check`, `Drop`).
const UNARY_DEADLINE: Duration = Duration::from_secs(5);
/// Handshake deadline for `PeerWalStream` open + `Opened` response so a stalled backup disk
/// cannot hang a writer's `fsync` or daemon drain (review #1540 #6491).
const OPEN_DEADLINE: Duration = Duration::from_secs(5);
/// How long a taker waits for its peer to fence the cell, and then for each record: not for them
/// all, of which there may be any number.
const RECOVERY_DEADLINE: Duration = Duration::from_secs(30);

fn check_admission(
    own: (Option<Region>, &str, &str),
    site: &str,
    bucket: &str,
    home: u32,
    root: u64,
) -> Result<(), Status> {
    peers::check_site(site).map_err(Status::invalid_argument)?;
    let home = u16::try_from(home)
        .map_err(|_| Status::invalid_argument(format!("home {home}: past a u16")))?;
    let theirs = (root != 0).then_some(Region { home, root });
    admits_site(own, (theirs, bucket, site)).map_err(Status::failed_precondition)
}

fn parse_cell(tenant: u64, cell: u64) -> Result<CellId, Status> {
    if cell == 0 {
        return Err(Status::invalid_argument("cell id must be non-zero"));
    }
    Ok(CellId { tenant, id: cell })
}

fn parse_wal_id(boot_id: u64, bytes: &[u8]) -> Result<WalId, Status> {
    if boot_id != 0 {
        let id = WalId::Boot(boot_id);
        if !bytes.is_empty() {
            let arr: [u8; 16] = bytes.try_into().map_err(|_| {
                Status::invalid_argument(format!("incarnation len {} != 16", bytes.len()))
            })?;
            if arr != id.to_wire_uuid() {
                return Err(Status::invalid_argument(
                    "boot_id and incarnation wire bytes disagree",
                ));
            }
        }
        return Ok(id);
    }
    let arr: [u8; 16] = bytes
        .try_into()
        .map_err(|_| Status::invalid_argument(format!("incarnation len {} != 16", bytes.len())))?;
    if !is_valid_wal_uuid(arr) {
        return Err(Status::invalid_argument("incarnation is not a valid RFC 9562 UUIDv7"));
    }
    let id = WalId::from_wire_uuid(arr);
    id.check().map_err(Status::invalid_argument)?;
    Ok(id)
}

/// What the status of a peer's failed read or write starts with: `INTERNAL` alone may be the
/// connection's.
const IO: &str = "peer_wal: io: ";

fn peer_wal_err_to_status(err: PeerWalError) -> Status {
    match err {
        PeerWalError::Draining => Status::unavailable("peer_wal: draining"),
        PeerWalError::Fenced { writer_epoch, promised_epoch } => Status::failed_precondition(
            format!("peer_wal: fenced writer_epoch={writer_epoch} promised={promised_epoch}"),
        ),
        PeerWalError::EpochConflict { existing_epoch } => Status::failed_precondition(format!(
            "peer_wal: epoch_conflict existing={existing_epoch}"
        )),
        PeerWalError::WrongIncarnation => {
            Status::failed_precondition("peer_wal: wrong_incarnation")
        }
        PeerWalError::NotOpen { cell, writer_epoch } => Status::failed_precondition(format!(
            "peer_wal: not_open cell={cell} epoch={writer_epoch}"
        )),
        PeerWalError::NoReplica => Status::failed_precondition("peer_wal: no_replica"),
        PeerWalError::ResourceExhausted => Status::resource_exhausted("peer_wal: disk full"),
        PeerWalError::BacklogFull { .. } => Status::resource_exhausted(format!("peer_wal: {err}")),
        PeerWalError::Invalid(msg) => Status::invalid_argument(msg),
        PeerWalError::Io(msg) => Status::internal(format!("{IO}{msg}")),
        PeerWalError::Unavailable(msg) => Status::unavailable(msg),
    }
}

fn status_to_peer_wal_err(status: Status) -> PeerWalError {
    let msg = status.message();
    match status.code() {
        Code::Unavailable if msg.contains("draining") => PeerWalError::Draining,
        Code::ResourceExhausted if msg.contains("disk full") => PeerWalError::ResourceExhausted,
        Code::InvalidArgument => PeerWalError::Invalid(msg.to_owned()),
        Code::Internal if let Some(failed) = msg.strip_prefix(IO) => {
            PeerWalError::Io(failed.to_owned())
        }
        Code::FailedPrecondition if msg.contains("wrong_incarnation") => {
            PeerWalError::WrongIncarnation
        }
        Code::FailedPrecondition if msg.contains("no_replica") => PeerWalError::NoReplica,
        Code::FailedPrecondition if msg.contains("fenced") => {
            let parse_u64 = |key: &str| {
                // Diagnostic-only epoch numbers in gRPC status text; fall back to 0 if an older
                // peer omits or formats them unexpectedly.
                msg.split_whitespace()
                    .find_map(|tok| tok.strip_prefix(key)?.parse::<u64>().ok())
                    .unwrap_or(0)
            };
            PeerWalError::Fenced {
                writer_epoch: parse_u64("writer_epoch="),
                promised_epoch: parse_u64("promised="),
            }
        }
        Code::FailedPrecondition if msg.contains("epoch_conflict") => {
            // Diagnostic-only epoch number in gRPC status text; fall back to 0 if absent.
            let existing_epoch = msg
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("existing=")?.parse::<u64>().ok())
                .unwrap_or(0);
            PeerWalError::EpochConflict { existing_epoch }
        }
        _ => PeerWalError::Unavailable(format!("{}: {msg}", status.code())),
    }
}

fn proto_to_record(
    commit_seq: u64,
    segment: u64,
    log_header: Vec<u8>,
    framed_record: Vec<u8>,
    own_extents: Vec<proto::PeerWalOwnExtent>,
) -> Result<ReplicaRecord, Status> {
    let own_extents = own_extents.into_iter().map(|e| (e.sequence, e.framed_bytes)).collect();
    let rec = ReplicaRecord {
        commit_seq,
        segment,
        log_header,
        framed_record,
        own_extents,
        completes_commit: true,
    };
    rec.check_bounds().map_err(peer_wal_err_to_status)?;
    Ok(rec)
}

fn record_to_append(record: &ReplicaRecord) -> proto::PeerWalAppend {
    proto::PeerWalAppend {
        commit_seq: record.commit_seq,
        segment: record.segment,
        log_header: record.log_header.clone(),
        framed_record: record.framed_record.clone(),
        own_extents: record
            .own_extents
            .iter()
            .map(|(seq, bytes)| proto::PeerWalOwnExtent {
                sequence: *seq,
                framed_bytes: bytes.clone(),
            })
            .collect(),
    }
}

fn record_to_chunk(record: ReplicaRecord) -> proto::PeerWalRecordChunk {
    proto::PeerWalRecordChunk {
        commit_seq: record.commit_seq,
        segment: record.segment,
        log_header: record.log_header,
        framed_record: record.framed_record,
        own_extents: record
            .own_extents
            .into_iter()
            .map(|(sequence, framed_bytes)| proto::PeerWalOwnExtent { sequence, framed_bytes })
            .collect(),
    }
}

/// Serves a bidirectional `PeerWalStream` session on this backup peer.
pub(crate) async fn serve_stream(
    daemon: Arc<Daemon>,
    own_bucket: String,
    own_region: Option<Region>,
    own_site: String,
    request: Request<Streaming<proto::PeerWalClientMsg>>,
) -> Result<Response<PeerWalServerStream>, Status> {
    let store = daemon
        .peer_wal_store()
        .cloned()
        .ok_or_else(|| Status::unavailable("peer WAL store is not enabled on this host"))?;
    let mut inbound = request.into_inner();
    // A stream that never says what it is for holds no replica here, and holds up no drain.
    let first = tokio::select! {
        biased;
        first = inbound.next() => first,
        () = crate::drain::started(&daemon) => {
            return Err(Status::unavailable("the extent daemon drains, as it is about to exit"));
        }
    }
    .ok_or_else(|| Status::invalid_argument("peer WAL stream closed before Open"))??;
    let Some(proto::peer_wal_client_msg::Body::Open(open)) = first.body else {
        return Err(Status::invalid_argument("first PeerWalStream message must be Open"));
    };
    check_admission(
        (own_region, &own_bucket, &own_site),
        &open.site,
        &open.bucket,
        open.home,
        open.root,
    )?;
    let cell = parse_cell(open.tenant, open.cell)?;
    let writer_epoch = open.writer_epoch;
    let session = store
        .open_replica(cell, writer_epoch, open.base_commit)
        .await
        .map_err(peer_wal_err_to_status)?;
    let incarnation = store.incarnation();

    let (tx, rx) = mpsc::channel::<Result<proto::PeerWalServerMsg, Status>>(STREAM_CHANNEL_CAP);
    let opened = proto::PeerWalServerMsg {
        body: Some(proto::peer_wal_server_msg::Body::Opened(proto::PeerWalOpened {
            incarnation: incarnation.to_wire_uuid().to_vec(),
            site: own_site,
            boot_id: store.boot_id(),
        })),
    };
    // Without waiting, as a call given up on here would leave the session with no stream.
    if tx.try_send(Ok(opened)).is_err() {
        store.mark_stream_disconnected(&session);
        return Ok(Response::new(ReceiverStream::new(rx)));
    }

    let task = async move {
        let mut dropped_cleanly = false;
        let mut drain_sent = false;
        // An append failed, which ended what the writer hears. The writer lives on, and goes on
        // without this peer once the bucket has what is here, however long that takes: until its
        // end of the stream ends too, it isn't lost, and the orphan drainer may not take its cell.
        // A later append would leave a gap, so none is taken.
        let mut refused = false;
        loop {
            tokio::select! {
                biased;
                draining = session.drain().wait_draining(), if !drain_sent && !refused => {
                    drain_sent = true;
                    if draining {
                        let msg = proto::PeerWalServerMsg {
                            body: Some(proto::peer_wal_server_msg::Body::DrainRequested(
                                proto::PeerWalDrainRequested {},
                            )),
                        };
                        if tx.send(Ok(msg)).await.is_err() {
                            break;
                        }
                    }
                }
                next = inbound.next() => {
                    let Some(item) = next else {
                        break;
                    };
                    let msg = match item {
                        Ok(msg) => msg,
                        Err(err) => {
                            // Stream is terminating; ignore send error if peer already disconnected.
                            let _ = tx.send(Err(err)).await;
                            break;
                        }
                    };
                    match msg.body {
                        Some(proto::peer_wal_client_msg::Body::Append(_)) if refused => {}
                        Some(proto::peer_wal_client_msg::Body::Append(app)) => {
                            let commit_seq = app.commit_seq;
                            let rec = proto_to_record(
                                app.commit_seq,
                                app.segment,
                                app.log_header,
                                app.framed_record,
                                app.own_extents,
                            );
                            let appended = match rec {
                                Ok(rec) => store
                                    .append(&session, &rec)
                                    .await
                                    .map_err(peer_wal_err_to_status),
                                Err(status) => Err(status),
                            };
                            if let Err(status) = appended {
                                refused = true;
                                // A writer gone by now shows as its end of the stream ends.
                                let _ = tx.send(Err(status)).await;
                                continue;
                            }
                            if bucket_cell::buggify!(0.15) {
                                bucket_cell::buggify::hold(Duration::from_millis(200)).await;
                            }
                            let ack = proto::PeerWalServerMsg {
                                body: Some(proto::peer_wal_server_msg::Body::Ack(
                                    proto::PeerWalAck { commit_seq },
                                )),
                            };
                            if tx.send(Ok(ack)).await.is_err() {
                                break;
                            }
                        }
                        Some(proto::peer_wal_client_msg::Body::Trim(trim)) => {
                            store.trim(&session, trim.through_segment).await;
                        }
                        Some(proto::peer_wal_client_msg::Body::Drop(drop)) => {
                            dropped_cleanly = true;
                            store.drop_session_with_id(&session, drop.drop_id).await;
                            break;
                        }
                        Some(proto::peer_wal_client_msg::Body::Open(_)) | None => {
                            // Stream is terminating; ignore send error if peer disconnected.
                            let _ = tx
                                .send(Err(Status::invalid_argument("unexpected PeerWalClientMsg")))
                                .await;
                            break;
                        }
                    }
                }
            }
        }
        if !dropped_cleanly {
            store.mark_stream_disconnected(&session);
        }
    };
    drop(tokio::spawn(task));
    Ok(Response::new(ReceiverStream::new(rx)))
}

/// Serves `PeerWalCheck` (`check_peer_before_take` preflight).
pub(crate) async fn serve_check(
    daemon: &Daemon,
    own_bucket: &str,
    own_region: Option<Region>,
    own_site: &str,
    request: Request<proto::PeerWalCheckRequest>,
) -> Result<Response<proto::PeerWalCheckResponse>, Status> {
    let req = request.into_inner();
    check_admission(
        (own_region, own_bucket, own_site),
        &req.site,
        &req.bucket,
        req.home,
        req.root,
    )?;
    let cell = parse_cell(req.tenant, req.cell)?;
    let expected = parse_wal_id(req.expected_boot_id, &req.expected_incarnation)?;
    let store = daemon
        .peer_wal_store()
        .ok_or_else(|| Status::unavailable("peer WAL store is not enabled on this host"))?;
    let matches = store.check_replica(cell, expected).map_err(peer_wal_err_to_status)?;
    Ok(Response::new(proto::PeerWalCheckResponse { matches }))
}

/// Serves `PeerWalFenceAndRead` (`fence_before_read` recovery).
pub(crate) async fn serve_fence_and_read(
    daemon: &Daemon,
    own_bucket: &str,
    own_region: Option<Region>,
    own_site: &str,
    request: Request<proto::PeerWalFenceAndReadRequest>,
) -> Result<Response<PeerWalChunkStream>, Status> {
    let req = request.into_inner();
    check_admission(
        (own_region, own_bucket, own_site),
        &req.site,
        &req.bucket,
        req.home,
        req.root,
    )?;
    let cell = parse_cell(req.tenant, req.cell)?;
    if req.new_epoch == 0 {
        return Err(Status::invalid_argument("new_epoch must be non-zero"));
    }
    let expected = parse_wal_id(req.expected_boot_id, &req.expected_incarnation)?;
    let store = daemon
        .peer_wal_store()
        .cloned()
        .ok_or_else(|| Status::unavailable("peer WAL store is not enabled on this host"))?;
    let records = store
        .fence_and_read(cell, req.new_epoch, expected)
        .await
        .map_err(peer_wal_err_to_status)?;
    let chunks = records.map(|record| match record {
        Ok(record) => Ok(record_to_chunk(record)),
        Err(err) => Err(peer_wal_err_to_status(err)),
    });
    Ok(Response::new(chunks.boxed()))
}

/// Serves `PeerWalDrop` (explicit post-CAS cleanup).
pub(crate) async fn serve_drop(
    daemon: &Daemon,
    own_bucket: &str,
    own_region: Option<Region>,
    own_site: &str,
    request: Request<proto::PeerWalDropRequest>,
) -> Result<Response<proto::PeerWalDropResponse>, Status> {
    let req = request.into_inner();
    check_admission(
        (own_region, own_bucket, own_site),
        &req.site,
        &req.bucket,
        req.home,
        req.root,
    )?;
    let cell = parse_cell(req.tenant, req.cell)?;
    let expected = parse_wal_id(req.expected_boot_id, &req.expected_incarnation)?;
    let store = daemon
        .peer_wal_store()
        .ok_or_else(|| Status::unavailable("peer WAL store is not enabled on this host"))?;
    store
        .drop_replica_with_id(cell, expected, req.writer_epoch, req.drop_id)
        .await
        .map_err(peer_wal_err_to_status)?;
    Ok(Response::new(proto::PeerWalDropResponse {}))
}

/// The appends sent on a stream and not answered yet, in order, each its commit and who waits.
#[derive(Default)]
struct Unanswered {
    waiting: VecDeque<(u64, oneshot::Sender<Result<(), PeerWalError>>)>,
    /// Why the peer answers no more of them, once it doesn't.
    ended: Option<PeerWalError>,
}

impl Unanswered {
    /// The peer answers nothing from now on, for `why`: fails each that waits.
    fn end(&mut self, why: PeerWalError) {
        for (_, waiter) in self.waiting.drain(..) {
            // Caller may have cancelled; ignore oneshot send error.
            let _ = waiter.send(Err(why.clone()));
        }
        self.ended.get_or_insert(why);
    }
}

/// Live gRPC stream handle implementing [`PeerWalStream`].
struct GrpcPeerWalStream {
    cell: CellId,
    peer: WalPeer,
    tx: mpsc::Sender<proto::PeerWalClientMsg>,
    unanswered: Arc<Mutex<Unanswered>>,
    drain_rx: DrainReceiver,
    /// Dropped with this: the reader of what the peer says goes with it, not before.
    _reading: oneshot::Sender<()>,
}

impl PeerWalStream for GrpcPeerWalStream {
    fn peer(&self) -> &WalPeer {
        &self.peer
    }

    fn append(&self, record: Arc<ReplicaRecord>) -> BoxFuture<'static, Result<(), PeerWalError>> {
        let tx = self.tx.clone();
        let unanswered = Arc::clone(&self.unanswered);
        let commit_seq = record.commit_seq;
        let msg = proto::PeerWalClientMsg {
            body: Some(proto::peer_wal_client_msg::Body::Append(record_to_append(&record))),
        };
        Box::pin(async move {
            let (ack_tx, ack_rx) = oneshot::channel();
            {
                let mut q = unanswered.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(why) = &q.ended {
                    return Err(why.clone());
                }
                q.waiting.push_back((commit_seq, ack_tx));
            }
            if tx.send(msg).await.is_err() {
                let closed = PeerWalError::Unavailable("peer stream closed".into());
                let mut q = unanswered.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                q.end(closed.clone());
                return Err(closed);
            }
            match tokio::time::timeout(Duration::from_secs(5), ack_rx).await {
                Ok(Ok(result)) => result,
                // Reader task dropped `ack_tx` because the stream closed.
                Ok(Err(_)) => Err(PeerWalError::Unavailable("peer stream closed".into())),
                Err(_) => Err(PeerWalError::Unavailable("peer append timed out".into())),
            }
        })
    }

    fn trim(&self, through_segment: u64) -> bool {
        let msg = proto::PeerWalClientMsg {
            body: Some(proto::peer_wal_client_msg::Body::Trim(proto::PeerWalTrim {
                through_segment,
            })),
        };
        // In order with the appends queued before it and after; the queue full, or the peer gone,
        // the replicator sends it later.
        self.tx.try_send(msg).is_ok()
    }

    fn drain_requested(&self) -> BoxFuture<'static, bool> {
        let rx = self.drain_rx.clone();
        Box::pin(async move { rx.wait_draining().await })
    }

    fn close(&self, drop_replica: bool) -> BoxFuture<'static, ()> {
        let tx = self.tx.clone();
        let cell = self.cell;
        let (backup_inc, writer_epoch) = (self.peer.incarnation, self.peer.epoch);
        Box::pin(async move {
            if drop_replica {
                let drop_id = bucket_cell::spec_trace::next_drop_id();
                if drop_id != 0 {
                    bucket_cell::trace_peer_wal!(
                        Some(cell),
                        bucket_cell::spec_trace::PeerWalEventKind::SendDropReplica {
                            backup_inc,
                            writer_epoch,
                            drop_id,
                        }
                    );
                }
                // Lost: the writer gone before it is sent, or the connection.
                if !bucket_cell::buggify!(0.25) {
                    let msg = proto::PeerWalClientMsg {
                        body: Some(proto::peer_wal_client_msg::Body::Drop(
                            proto::PeerWalStreamDrop { drop_id },
                        )),
                    };
                    // Best-effort drop on stream close; peer drops on disconnect or next GC pass.
                    let _ = tx.send(msg).await;
                }
            }
        })
    }
}

/// The BUGGIFY site at which a taker, the cell's head its own already, doesn't reach the peer whose
/// replica it is to read.
const FENCE_LOST: &str = "peer_wal.fence_lost";

/// gRPC-backed [`PeerWalClient`] owned by [`Daemon`].
pub(crate) struct GrpcPeerWalClient {
    daemon: Weak<Daemon>,
    bucket: String,
    region: Option<Region>,
    site: String,
    zone: Option<String>,
    recovery_limit: RecoveryLimit,
    pick_seq: std::sync::atomic::AtomicU64,
}

impl GrpcPeerWalClient {
    pub(crate) fn new(
        daemon: &Arc<Daemon>,
        bucket: String,
        region: Option<Region>,
        site: String,
        zone: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            daemon: Arc::downgrade(daemon),
            bucket,
            region,
            site,
            zone,
            recovery_limit: daemon.recovery_limit(),
            pick_seq: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn region_fields(&self) -> (u32, u64) {
        self.region.map_or((0, 0), |r| (u32::from(r.home), r.root))
    }

    fn is_self_addr(daemon: &Daemon, addr: &str) -> bool {
        peers::address_on(daemon).is_some_and(|own| own == addr)
    }

    /// Whether `peer` is this process, whatever address its writer knew it by.
    fn is_self(daemon: &Daemon, peer: &WalPeer) -> bool {
        daemon.peer_wal_incarnation() == Some(peer.incarnation)
            || Self::is_self_addr(daemon, &peer.addr)
    }
}

impl PeerWalClient for GrpcPeerWalClient {
    fn recovery_limit(&self) -> u64 {
        self.recovery_limit.bytes()
    }

    fn pick_peer(&self, exclude: &[String]) -> Option<String> {
        let daemon = self.daemon.upgrade()?;
        let seq = self.pick_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let key = format!("peer-wal-{seq}");
        cladefs_core::bucket::peers_on(&daemon.host)?.pick_wal_peer(
            &key,
            self.zone.as_deref().unwrap_or(""),
            exclude,
        )
    }

    fn check_peer(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<bool, PeerWalError>> {
        let daemon = self.daemon.upgrade();
        let peer = peer.clone();
        let bucket = self.bucket.clone();
        let site = self.site.clone();
        let (home, root) = self.region_fields();
        Box::pin(async move {
            let Some(daemon) = daemon else {
                return Err(PeerWalError::Unavailable("daemon dropped".into()));
            };
            if Self::is_self(&daemon, &peer) {
                let store = daemon
                    .peer_wal_store()
                    .ok_or_else(|| PeerWalError::Unavailable("no local peer WAL store".into()))?;
                return store.check_replica(cell, peer.incarnation);
            }
            let (mut client, _channel) =
                peers::client_on(&daemon, &peer.addr).map_err(PeerWalError::Unavailable)?;
            let mut req = Request::new(proto::PeerWalCheckRequest {
                site,
                bucket,
                home,
                root,
                tenant: cell.tenant,
                cell: cell.id,
                expected_incarnation: peer.incarnation.to_wire_uuid().to_vec(),
                expected_boot_id: peer.incarnation.boot_id().unwrap_or(0),
            });
            req.set_timeout(UNARY_DEADLINE);
            let resp = client.peer_wal_check(req).await.map_err(status_to_peer_wal_err)?;
            Ok(resp.into_inner().matches)
        })
    }

    fn fence_and_read(
        &self,
        cell: CellId,
        new_epoch: u64,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>> {
        let daemon = self.daemon.upgrade();
        let peer = peer.clone();
        let bucket = self.bucket.clone();
        let site = self.site.clone();
        let (home, root) = self.region_fields();
        Box::pin(async move {
            let Some(daemon) = daemon else {
                return Err(PeerWalError::Unavailable("daemon dropped".into()));
            };
            if Self::is_self(&daemon, &peer) {
                let store = daemon
                    .peer_wal_store()
                    .ok_or_else(|| PeerWalError::Unavailable("no local peer WAL store".into()))?;
                return store.fence_and_read(cell, new_epoch, peer.incarnation).await;
            }
            if bucket_cell::buggify!(0.1, FENCE_LOST) {
                return Err(PeerWalError::Unavailable("its fence lost, simulated".into()));
            }
            let (mut client, channel) =
                peers::client_on(&daemon, &peer.addr).map_err(PeerWalError::Unavailable)?;
            let mut req = Request::new(proto::PeerWalFenceAndReadRequest {
                site,
                bucket,
                home,
                root,
                tenant: cell.tenant,
                cell: cell.id,
                new_epoch,
                expected_incarnation: peer.incarnation.to_wire_uuid().to_vec(),
                expected_boot_id: peer.incarnation.boot_id().unwrap_or(0),
            });
            req.set_timeout(RECOVERY_DEADLINE);
            let chunks = client
                .peer_wal_fence_and_read(req)
                .await
                .map_err(status_to_peer_wal_err)?
                .into_inner();
            // With the channel, which stays the daemon's for as long as it is read.
            let records = stream::try_unfold((chunks, channel), |(mut chunks, channel)| async {
                let next = tokio::time::timeout(RECOVERY_DEADLINE, chunks.next()).await;
                let chunk = next.map_err(|_| {
                    PeerWalError::Unavailable(format!("no record came for {RECOVERY_DEADLINE:?}"))
                })?;
                let Some(chunk) = chunk else { return Ok(None) };
                let chunk = chunk.map_err(status_to_peer_wal_err)?;
                let record = proto_to_record(
                    chunk.commit_seq,
                    chunk.segment,
                    chunk.log_header,
                    chunk.framed_record,
                    chunk.own_extents,
                );
                Ok(Some((record.map_err(status_to_peer_wal_err)?, (chunks, channel))))
            });
            Ok(records.boxed())
        })
    }

    fn open_stream(
        &self,
        cell: CellId,
        writer_epoch: u64,
        base_commit: u64,
        addr: &str,
    ) -> BoxFuture<'static, Result<Arc<dyn PeerWalStream>, PeerWalError>> {
        let daemon = self.daemon.upgrade();
        let addr = addr.to_owned();
        let bucket = self.bucket.clone();
        let site = self.site.clone();
        let (home, root) = self.region_fields();
        Box::pin(async move {
            let Some(daemon) = daemon else {
                return Err(PeerWalError::Unavailable("daemon dropped".into()));
            };
            let (mut client, _channel) =
                peers::client_on(&daemon, &addr).map_err(PeerWalError::Unavailable)?;
            let (tx, rx) = mpsc::channel::<proto::PeerWalClientMsg>(STREAM_CHANNEL_CAP);
            let open_msg = proto::PeerWalClientMsg {
                body: Some(proto::peer_wal_client_msg::Body::Open(proto::PeerWalOpen {
                    site,
                    bucket,
                    home,
                    root,
                    tenant: cell.tenant,
                    cell: cell.id,
                    writer_epoch,
                    base_commit,
                })),
            };
            tx.send(open_msg)
                .await
                .map_err(|_| PeerWalError::Unavailable("peer stream closed".into()))?;
            let (mut inbound, first) = tokio::time::timeout(OPEN_DEADLINE, async {
                let mut inbound = client
                    .peer_wal_stream(ReceiverStream::new(rx))
                    .await
                    .map_err(status_to_peer_wal_err)?
                    .into_inner();
                let first = inbound
                    .next()
                    .await
                    .ok_or_else(|| {
                        PeerWalError::Unavailable("peer closed stream before Opened".into())
                    })?
                    .map_err(status_to_peer_wal_err)?;
                Ok::<_, PeerWalError>((inbound, first))
            })
            .await
            .map_err(|_| PeerWalError::Unavailable("peer open timed out".into()))??;
            let Some(proto::peer_wal_server_msg::Body::Opened(opened)) = first.body else {
                return Err(PeerWalError::Invalid(
                    "expected PeerWalOpened as first server frame".into(),
                ));
            };
            let incarnation = parse_wal_id(opened.boot_id, &opened.incarnation)
                .map_err(status_to_peer_wal_err)?;
            let wal_peer = WalPeer { epoch: writer_epoch, incarnation, addr };

            let unanswered = Arc::<Mutex<Unanswered>>::default();
            let (drain_tx, drain_rx) = drain_channel();
            let (reading, stream_dropped) = oneshot::channel();

            let unanswered_bg = Arc::clone(&unanswered);
            drop(tokio::spawn(async move {
                let mut err_reason: Option<PeerWalError> = None;
                while let Some(item) = inbound.next().await {
                    match item {
                        Ok(msg) => match msg.body {
                            Some(proto::peer_wal_server_msg::Body::Ack(ack)) => {
                                // Server ACKs each `Append` strictly in FIFO order; pop at most
                                // one waiter matching `ack.commit_seq` so multi-segment commits
                                // sharing one `commit_seq` each wait for their own ACK
                                // (review #1540 #6488).
                                let q = &mut unanswered_bg
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .waiting;
                                while let Some((seq, _)) = q.front() {
                                    let seq = *seq;
                                    if seq < ack.commit_seq {
                                        if let Some((_, waiter)) = q.pop_front() {
                                            // Caller may have cancelled; ignore oneshot send error.
                                            let _ = waiter.send(Ok(()));
                                        }
                                    } else if seq == ack.commit_seq {
                                        if let Some((_, waiter)) = q.pop_front() {
                                            // Caller may have cancelled; ignore oneshot send error.
                                            let _ = waiter.send(Ok(()));
                                        }
                                        break;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            Some(proto::peer_wal_server_msg::Body::DrainRequested(_)) => {
                                drain_tx.trigger();
                            }
                            Some(proto::peer_wal_server_msg::Body::Opened(_)) | None => {}
                        },
                        Err(status) => {
                            err_reason = Some(status_to_peer_wal_err(status));
                            break;
                        }
                    }
                }
                let reason = err_reason
                    .unwrap_or_else(|| PeerWalError::Unavailable("peer stream ended".into()));
                unanswered_bg.lock().unwrap_or_else(std::sync::PoisonError::into_inner).end(reason);
                // Tells who watches for a drain that the peer is gone, whether an append waits or
                // not.
                drop(drain_tx);
                // A peer that refused an append serves the stream on, and takes this writer for
                // lost once it ends: dropping `inbound` would end it, as madsim's tonic does.
                // Never sent, only dropped.
                let _ = stream_dropped.await;
                drop(inbound);
            }));

            Ok(Arc::new(GrpcPeerWalStream {
                cell,
                peer: wal_peer,
                tx,
                unanswered,
                drain_rx,
                _reading: reading,
            }) as Arc<dyn PeerWalStream>)
        })
    }

    fn drop_replica(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<(), PeerWalError>> {
        let daemon = self.daemon.upgrade();
        let peer = peer.clone();
        let bucket = self.bucket.clone();
        let site = self.site.clone();
        let (home, root) = self.region_fields();
        Box::pin(async move {
            let drop_id = bucket_cell::spec_trace::next_drop_id();
            if drop_id != 0 {
                bucket_cell::trace_peer_wal!(
                    Some(cell),
                    bucket_cell::spec_trace::PeerWalEventKind::SendDropReplica {
                        backup_inc: peer.incarnation,
                        writer_epoch: peer.epoch,
                        drop_id,
                    }
                );
            }
            // Sent once, and lost as its peer or its sender is: the peer then sees to it itself
            // (`spawn_orphan_drainer`).
            fail::fail_point!("peer_wal::drop", |_| {
                Err(PeerWalError::Unavailable("failpoint: the drop is lost".into()))
            });
            if bucket_cell::buggify!(0.25) {
                return Err(PeerWalError::Unavailable("buggify: the drop is lost".into()));
            }
            let Some(daemon) = daemon else {
                return Err(PeerWalError::Unavailable("daemon dropped".into()));
            };
            if Self::is_self(&daemon, &peer) {
                let store = daemon
                    .peer_wal_store()
                    .ok_or_else(|| PeerWalError::Unavailable("no local peer WAL store".into()))?;
                return store
                    .drop_replica_with_id(cell, peer.incarnation, peer.epoch, drop_id)
                    .await;
            }
            let (mut client, _channel) =
                peers::client_on(&daemon, &peer.addr).map_err(PeerWalError::Unavailable)?;
            let mut req = Request::new(proto::PeerWalDropRequest {
                site,
                bucket,
                home,
                root,
                tenant: cell.tenant,
                cell: cell.id,
                writer_epoch: peer.epoch,
                expected_incarnation: peer.incarnation.to_wire_uuid().to_vec(),
                expected_boot_id: peer.incarnation.boot_id().unwrap_or(0),
                drop_id,
            });
            req.set_timeout(UNARY_DEADLINE);
            client.peer_wal_drop(req).await.map_err(status_to_peer_wal_err)?;
            Ok(())
        })
    }
}

/// Spawns the background orphan self-drainer task for `store`.
///
/// Whenever a replica's writer is gone and nobody dropped it (its writer or the one that took the
/// cell crashed first, or the `Drop` was lost, which is sent once), the orphan drainer checks
/// `<C>head` after `ORPHAN_GRACE` (`DRAIN_ORPHAN_GRACE` on `SIGTERM` controlled drain):
/// - If `<C>head.wal_peer` no longer names this `(incarnation, writer_epoch)` (or the cell is
///   deleted), it drops the stale local replica immediately, fenced or not.
/// - If it does, but another writer has the cell (i.e. `head.epoch > writer_epoch` and
///   `head.holder` is not this replica's own self-drain holder), it leaves both to that writer.
/// - Otherwise, it takes the cell with `Still::Peer { peer: self_peer, epoch: head.epoch }` using
///   its stable per-replica self-drain holder (never fencing a live replacement writer, nor moving
///   the cell out of the directory `<C>head` names), stages and uploads the recovered tail to
///   object storage, clears `<C>head.wal_peer = None`, and drops the replica. Failed attempts
///   retry with bounded exponential backoff.
pub(crate) fn spawn_orphan_drainer(daemon: Arc<Daemon>, store: Arc<PeerWalStore>) {
    let daemon_bg = Arc::clone(&daemon);
    drop(daemon.spawn(async move {
        loop {
            if crate::drain::draining(&daemon_bg) && store.active_count() == 0 {
                return;
            }
            // Honor `ORPHAN_GRACE` (60 s) when not draining so a non-draining backup never
            // prematurely fences a writer paused for live migration (`quiesce_handover` ->
            // `start_cell_handover`) or reopening across `ZOMBIE_HOLD` delays.
            let grace = if store.is_draining() { DRAIN_ORPHAN_GRACE } else { ORPHAN_GRACE };
            let orphans = store.orphaned_since(grace);
            for orphan in orphans {
                // Counted before the store is looked at: a drain that finds it empty finds this
                // work too, or this finds the store empty, and begins none.
                let _doing = daemon_bg.cleanup_work.track();
                if crate::drain::draining(&daemon_bg) && store.active_count() == 0 {
                    return;
                }
                drain_one_orphan(&daemon_bg, &store, &orphan).await;
            }
            if crate::drain::draining(&daemon_bg) && store.active_count() == 0 {
                return;
            }
            let drain_notify = store.listen_drain();
            let sleep = tokio::time::sleep(if store.is_draining() {
                Duration::from_millis(50)
            } else {
                ORPHAN_POLL
            });
            tokio::select! {
                biased;
                () = drain_notify => {}
                () = sleep => {}
            }
        }
    }));
}

async fn drain_one_orphan(
    daemon: &Arc<Daemon>,
    store: &Arc<PeerWalStore>,
    orphan: &ReplicaSession,
) {
    let (cell, writer_epoch) = orphan.writer();
    let bucket = match crate::storage::daemon_bucket_on(daemon) {
        Ok(b) => b,
        Err(err) => {
            log::warn!("cladefsd: peer WAL orphan drainer resolving bucket for {cell}: {err}");
            store.defer_orphan_drain(cell, writer_epoch);
            return;
        }
    };
    let read = match bucket_cell::head::read(&*bucket, cell).await {
        Ok(read) => read,
        Err(err) => {
            log::warn!("cladefsd: peer WAL orphan drainer reading head for {cell}: {err}");
            store.defer_orphan_drain(cell, writer_epoch);
            return;
        }
    };
    let head = match read.head() {
        Ok(Some(head)) if !head.deleted() => head,
        Ok(_) => {
            // Cell deleted or absent: orphan background sweep, no writer drop RPC.
            store.sweep_session(orphan).await;
            return;
        }
        Err(err) => {
            log::warn!("cladefsd: peer WAL orphan drainer decoding head for {cell}: {err}");
            store.defer_orphan_drain(cell, writer_epoch);
            return;
        }
    };
    let ours = |peer: &WalPeer| peer.names(writer_epoch, store.incarnation());
    let Some(self_peer) = head.wal_peer.clone().filter(ours) else {
        // Already superseded, detached, or replaced: safe to drop our local replica, unless the
        // writer opened another stream to it while the head was read, which names it next. One a
        // taker fenced too, whose `Drop` never came: the taker lets go of the head only once the
        // bucket has all the replica holds.
        store.sweep_session(orphan).await;
        return;
    };
    let retry_self_drain = head.epoch != self_peer.epoch
        && store.is_self_drain_holder(cell, writer_epoch, head.holder);
    if head.epoch != self_peer.epoch && !retry_self_drain {
        // A replacement writer or a hand-over took `<C>head` already, preserving
        // `wal_peer` until it finishes recovering/uploading the tail. Never fence it, keep our
        // local replica intact until `<C>head.wal_peer` is cleared, and back off polling `<C>head`.
        store.defer_orphan_drain(cell, writer_epoch);
        return;
    }
    if retry_self_drain {
        bucket_cell::buggify::probe("peer_wal.orphan_drain_retried");
    } else {
        // Re-check disconnect right before taking `<C>head` so a writer that reconnected while we
        // read the bucket is never fenced (review #1540 #6489).
        if bucket_cell::buggify!(0.25) {
            bucket_cell::buggify::hold(Duration::from_millis(500)).await;
        }
        if !store.is_disconnected(cell, writer_epoch) {
            return;
        }
    }

    // Create a temporary scratch cell dir on a managed disk to stage, upload, and clear `wal_peer`.
    let Some(pool) = daemon.disk_pool() else {
        return;
    };
    let Some(disk) = pool.disks().first() else {
        return;
    };
    let root = disk.cells_dir.parent().unwrap_or(&disk.cells_dir);
    let scratch = root.join(local_cell::peer_wal::PEER_WAL_SUBDIR).join(format!(
        "orphan-drain-{}-{}-{}",
        base32_id::Padded(cell.tenant),
        base32_id::Padded(cell.id),
        writer_epoch,
    ));
    // Best-effort cleanup of any stale scratch dir from a prior orphan-drain attempt.
    let _ = host_fs::aio::remove_dir_all(&scratch).await;
    let kind = head.kind.unwrap_or(bucket_cell::cell::Kind::Disk);
    let Some(drain_holder) = store.get_or_set_self_drain_holder(cell, writer_epoch, || {
        bucket_cell::Bucket::random_u64(&*bucket).max(1)
    }) else {
        return;
    };
    let open_res = crate::cells::open_orphan_peer_wal(
        daemon,
        &scratch,
        cell,
        kind,
        head.token,
        bucket_cell::head::Still::Peer { peer: self_peer, epoch: head.epoch },
        drain_holder,
    )
    .await;
    let mut succeeded = false;
    match open_res {
        Ok(open_cell) => {
            let uploaded = open_cell.wait_uploaded().await;
            if let Err(err) = uploaded {
                log::warn!("cladefsd: peer WAL orphan drainer upload failed for {cell}: {err:?}");
            } else if let Err(err) = open_cell.detach_wal_if_caught_up().await {
                log::warn!("cladefsd: peer WAL orphan drainer detach failed for {cell}: {err:?}");
            } else {
                succeeded = true;
            }
            // Logged by the close itself: what it held is the bucket's, or its peer's still.
            let _ = open_cell.close().await;
        }
        Err(err) => {
            log::info!("cladefsd: peer WAL orphan drainer skipped {cell}: {err}");
        }
    }
    if !succeeded {
        store.defer_orphan_drain(cell, writer_epoch);
    }
    // Best-effort removal of ephemeral orphan-drain scratch dir; wiped again on next boot.
    let _ = host_fs::aio::remove_dir_all(&scratch).await;
    // What it had is the bucket's, or the replica's still, which a drain counts as such.
    daemon.host.local().strike_closed(&scratch);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_epoch_conflict_and_fenced_epochs() {
        let conflict =
            status_to_peer_wal_err(peer_wal_err_to_status(PeerWalError::EpochConflict {
                existing_epoch: 42,
            }));
        assert!(
            matches!(conflict, PeerWalError::EpochConflict { existing_epoch: 42 }),
            "{conflict:?}"
        );
        let fenced = status_to_peer_wal_err(peer_wal_err_to_status(PeerWalError::Fenced {
            writer_epoch: 7,
            promised_epoch: 11,
        }));
        assert!(
            matches!(fenced, PeerWalError::Fenced { writer_epoch: 7, promised_epoch: 11 }),
            "{fenced:?}"
        );
        let gone = status_to_peer_wal_err(peer_wal_err_to_status(PeerWalError::NoReplica));
        assert_eq!(gone, PeerWalError::NoReplica);
    }
}
