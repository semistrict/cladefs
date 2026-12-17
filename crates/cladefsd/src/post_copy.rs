// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Volatile RAM hand-over. The trusted VM manager keeps the source paused.
//! Read outside its fault loop: reading a cold source page can itself fault.
//! Only the destination's fault loop installs bytes, so a background transfer
//! cannot race a fault and overwrite a subsequent store from the guest.

use crate::peers;
use crate::peers::proto::{RamRegion, ReadGuestRamRequest, ReadGuestRamResponse};
use cladefs_core::{Errno, pages::page_size};
use cladefs_wire::memory_backend::GuestRegion;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;
use tonic::Status;

// Keep at most 256 KiB of page payload in flight per guest. Reserve
// one credit for a fault outside the background sweep.
const CHUNK: u64 = 64 << 10;
const READS: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(10);
type Ticket = [u8; 32];

fn layout(regions: &[GuestRegion]) -> Vec<RamRegion> {
    regions
        .iter()
        .filter(|r| r.pmem_id.is_none())
        .map(|r| RamRegion {
            offset: r.offset,
            size: r.size as u64,
            guest_phys_addr: r.guest_phys_addr,
        })
        .collect()
}

fn ticket() -> Ticket {
    let mut bytes = [0; 32];
    for part in bytes.chunks_exact_mut(8) {
        part.copy_from_slice(
            &node_local::sim_random_u64().unwrap_or_else(rand::random).to_ne_bytes(),
        );
    }
    bytes
}

impl crate::Daemon {
    pub fn ram_exports(&self) -> &Exports {
        #[cfg(madsim)]
        return &self.ram_exports;
        #[cfg(not(madsim))]
        return &self.memory_backends.exports;
    }
}

type ReadRam = dyn Fn(u64, &mut [u8]) -> std::io::Result<()> + Send + Sync;

/// One export per connected VM, removed with its LiveGuard. A ticket can only
/// be redeemed by the first receiving backend, even if a load is retried.
#[derive(Default)]
pub struct Exports {
    active: Mutex<HashMap<Ticket, Arc<Source>>>,
}

struct Backend {
    tenant: u64,
    regions: Vec<GuestRegion>,
    read: Box<ReadRam>,
}

struct Source {
    backend: Arc<Backend>,
    receiver: OnceLock<Ticket>,
    busy: Arc<tokio::sync::Semaphore>,
}

#[derive(Clone)]
pub struct Endpoint {
    backend: Arc<Backend>,
    incoming: Option<(Ticket, tokio::sync::watch::Receiver<bool>)>,
}

impl Endpoint {
    pub fn new(
        tenant: u64,
        regions: Vec<GuestRegion>,
        read: impl Fn(u64, &mut [u8]) -> std::io::Result<()> + Send + Sync + 'static,
        incoming: Option<&Incoming>,
    ) -> Self {
        Self {
            backend: Arc::new(Backend { tenant, regions, read: Box::new(read) }),
            incoming: incoming.map(|i| {
                (
                    i.request.transfer.as_slice().try_into().expect("validated ticket"),
                    i.done.subscribe(),
                )
            }),
        }
    }

    pub async fn wait(self, key: &[u8]) -> Result<(), Errno> {
        let (ticket, mut done) = self.incoming.ok_or(Errno::ESTALE)?;
        if ticket != key {
            return Err(Errno::ESTALE);
        }
        done.wait_for(|v| *v).await.map(|_| ()).map_err(|_| Errno::EIO)
    }
}

impl Exports {
    pub fn start(&self, endpoint: &Endpoint) -> Result<Vec<u8>, Errno> {
        if endpoint.incoming.as_ref().is_some_and(|(_, done)| !*done.borrow()) {
            return Err(Errno::EBUSY);
        }
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((key, _)) =
            active.iter().find(|(_, s)| Arc::ptr_eq(&s.backend, &endpoint.backend))
        {
            return Ok(key.to_vec());
        }
        let ticket = ticket();
        if active.contains_key(&ticket) {
            return Err(Errno::EAGAIN);
        }
        active.insert(
            ticket,
            Arc::new(Source {
                backend: endpoint.backend.clone(),
                receiver: OnceLock::new(),
                busy: Arc::new(tokio::sync::Semaphore::new(READS)),
            }),
        );
        Ok(ticket.to_vec())
    }

    pub fn revoke(&self, endpoint: &Endpoint) {
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, s| !Arc::ptr_eq(&s.backend, &endpoint.backend));
    }

    pub fn end(&self, endpoint: &Endpoint, key: &[u8]) -> Result<(), Errno> {
        let ticket: Ticket = key.try_into().map_err(|_| Errno::EINVAL)?;
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(source) = active.get(&ticket) else {
            // A lost revoke response can be retried, but never acknowledge
            // an old ticket if a different export of this VM is still live.
            return if active.values().any(|s| Arc::ptr_eq(&s.backend, &endpoint.backend)) {
                Err(Errno::ESTALE)
            } else {
                Ok(())
            };
        };
        if !Arc::ptr_eq(&source.backend, &endpoint.backend) {
            return Err(Errno::ESTALE);
        }
        let _idle =
            source.busy.clone().try_acquire_many_owned(READS as u32).map_err(|_| Errno::EBUSY)?;
        active.remove(&ticket);
        Ok(())
    }

    pub(crate) async fn read_ram(
        &self,
        req: ReadGuestRamRequest,
    ) -> Result<ReadGuestRamResponse, Status> {
        let ticket: Ticket = req
            .transfer
            .as_slice()
            .try_into()
            .map_err(|_| Status::invalid_argument("invalid transfer"))?;
        let receiver: Ticket = req
            .receiver
            .as_slice()
            .try_into()
            .map_err(|_| Status::invalid_argument("invalid receiver"))?;
        let (guest, addr, guard) = {
            let active = self.exports.active.lock().unwrap_or_else(PoisonError::into_inner);
            let s = active
                .get(&ticket)
                .filter(|s| s.backend.tenant == req.tenant)
                .ok_or_else(|| Status::not_found("no RAM transfer"))?;
            if req.length == 0 {
                if req.offset != 0 || req.layout != layout(&s.backend.regions) {
                    return Err(Status::failed_precondition("RAM layouts differ"));
                }
                if s.receiver.get_or_init(|| receiver) != &receiver {
                    return Err(Status::already_exists("RAM transfer already bound"));
                }
                return Ok(ReadGuestRamResponse { data: Vec::new() });
            }
            if s.receiver.get() != Some(&receiver) || !req.layout.is_empty() {
                return Err(Status::failed_precondition("RAM transfer not bound"));
            }
            let addr =
                translate(&s.backend.regions, req.offset, u64::from(req.length), page_size())
                    .ok_or_else(|| Status::invalid_argument("invalid RAM range"))?;
            let guard = s
                .busy
                .clone()
                .try_acquire_owned()
                .map_err(|_| Status::resource_exhausted("RAM read pending"))?;
            (s.backend.clone(), addr, guard)
        };
        crate::run::off_the_runtime(move || {
            let _guard = guard;
            let mut data = vec![0; req.length as usize];
            (guest.read)(addr, &mut data).map_err(|_| Status::unavailable("reading paused RAM"))?;
            Ok(ReadGuestRamResponse { data })
        })
        .await
        .map_err(|_| Status::internal("RAM reader failed"))?
    }
}

/// Only validated RAM regions, never pmem or a peer-supplied virtual address.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn translate(regions: &[GuestRegion], offset: u64, len: u64, page: u64) -> Option<u64> {
    if len == 0 || len > CHUNK || !len.is_multiple_of(page) || !offset.is_multiple_of(page) {
        return None;
    }
    regions.iter().find_map(|r| {
        let within = offset.checked_sub(r.offset)?;
        if r.pmem_id.is_some() || within.checked_add(len)? > r.size as u64 {
            return None;
        }
        r.base_host_virt_addr.checked_add(within)
    })
}

/// A bit for each aligned chunk of a region. The cursor only advances,
/// including when demand faults have already copied a later chunk.
struct Pending {
    copied: Vec<bool>,
    cursor: usize,
}

struct Flight {
    index: usize,
    start: u64,
    reply: tokio::sync::oneshot::Receiver<Result<Vec<u8>, String>>,
}

pub struct Incoming {
    regions: Vec<GuestRegion>,
    client: peers::Client,
    _channel: peers::PeerChannel,
    request: ReadGuestRamRequest,
    pending: Vec<Pending>,
    flights: Vec<Flight>,
    region: usize,
    done: tokio::sync::watch::Sender<bool>,
}

/// One ready chunk goes to the sole installer. Never schedule more work
/// before installing it. A failed install drops the session without signalling completion.
pub enum Progress {
    Ready { index: usize, start: u64, bytes: Vec<u8> },
    Pending,
    Done,
}

impl Incoming {
    pub async fn bind(
        daemon: &crate::Daemon,
        tenant: u64,
        regions: Vec<GuestRegion>,
        source: (String, Vec<u8>),
    ) -> Result<Self, String> {
        let (peer, transfer) = source;
        if transfer.len() != 32 {
            return Err("invalid post-copy ticket".into());
        }
        let (client, channel) = peers::client_on(daemon, &peer)?;
        let (done, _) = tokio::sync::watch::channel(false);
        let mut incoming = Self {
            client,
            _channel: channel,
            request: ReadGuestRamRequest {
                transfer,
                receiver: ticket().to_vec(),
                tenant,
                site: peers::site_on(daemon).to_owned(),
                layout: layout(&regions),
                offset: 0,
                length: 0,
            },
            flights: Vec::with_capacity(READS - 1),
            pending: regions
                .iter()
                .map(|r| Pending {
                    copied: vec![
                        false;
                        if r.pmem_id.is_some() {
                            0
                        } else {
                            r.size.div_ceil(CHUNK as usize)
                        }
                    ],
                    cursor: 0,
                })
                .collect(),
            regions,
            region: 0,
            done,
        };
        Self::fetch(incoming.client.clone(), incoming.request.clone()).await?;
        incoming.request.layout.clear();
        Ok(incoming)
    }

    async fn fetch(
        mut client: peers::Client,
        request: ReadGuestRamRequest,
    ) -> Result<Vec<u8>, String> {
        let length = request.length;
        let response = tokio::time::timeout(TIMEOUT, async {
            let mut delay = Duration::from_millis(10);
            loop {
                match client.read_guest_ram(request.clone()).await {
                    // The source stays paused, so a lost response can be retried.
                    Err(e)
                        if matches!(
                            e.code(),
                            tonic::Code::Unavailable | tonic::Code::ResourceExhausted
                        ) =>
                    {
                        tokio::time::sleep(delay).await;
                        delay = (2 * delay).min(Duration::from_millis(250));
                    }
                    response => break response,
                }
            }
        })
        .await
        .map_err(|_| "post-copy peer timed out".to_string())?
        .map_err(|e| format!("post-copy peer: {}", e.code()))?
        .into_inner();
        if response.data.len() != length as usize {
            return Err("wrong post-copy response size".into());
        }
        Ok(response.data)
    }

    fn request_for(&self, r: &GuestRegion, start: u64) -> ReadGuestRamRequest {
        ReadGuestRamRequest {
            offset: r.offset + start,
            length: (r.size as u64 - start).min(CHUNK) as u32,
            ..self.request.clone()
        }
    }

    fn next(&mut self) -> Option<(usize, u64)> {
        while let Some(region) = self.pending.get_mut(self.region) {
            while let Some(&copied) = region.copied.get(region.cursor) {
                let start = region.cursor as u64 * CHUNK;
                region.cursor += 1;
                if !copied {
                    return Some((self.region, start));
                }
            }
            self.region += 1;
        }
        None
    }

    /// Demand and background paths share one installer. A demand fault
    /// joins a speculative read, so no late result can overwrite a guest store.
    pub async fn demand(
        &mut self,
        index: usize,
        offset: u64,
    ) -> Result<Option<(u64, Vec<u8>)>, String> {
        let chunk = (offset / CHUNK) as usize;
        if self.pending[index].copied[chunk] {
            return Ok(None);
        }
        let start = chunk as u64 * CHUNK;
        let bytes = if let Some(i) =
            self.flights.iter().position(|f| (f.index, f.start) == (index, start))
        {
            self.flights
                .swap_remove(i)
                .reply
                .await
                .map_err(|_| "post-copy read cancelled".to_owned())??
        } else {
            Self::fetch(self.client.clone(), self.request_for(&self.regions[index], start)).await?
        };
        Ok(Some((start, bytes)))
    }

    pub fn installed(&mut self, index: usize, start: u64) {
        self.pending[index].copied[(start / CHUNK) as usize] = true;
    }

    /// Caller spawns the read on its host and wakes the installer when it returns true.
    pub fn background(&mut self) -> Option<impl Future<Output = bool> + use<>> {
        if self.flights.len() >= READS - 1 {
            return None;
        }
        let (index, start) = self.next()?;
        let request = self.request_for(&self.regions[index], start);
        let client = self.client.clone();
        let (mut tx, reply) = tokio::sync::oneshot::channel();
        self.flights.push(Flight { index, start, reply });
        Some(async move {
            tokio::select! {
                _ = tx.closed() => false,
                response = Self::fetch(client, request) => tx.send(response).is_ok(),
            }
        })
    }

    pub fn advance(&mut self) -> Result<Progress, String> {
        for (i, flight) in self.flights.iter_mut().enumerate() {
            use tokio::sync::oneshot::error::TryRecvError;
            match flight.reply.try_recv() {
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Closed) => return Err("post-copy read cancelled".into()),
                Ok(result) => {
                    let flight = self.flights.swap_remove(i);
                    return Ok(Progress::Ready {
                        index: flight.index,
                        start: flight.start,
                        bytes: result?,
                    });
                }
            }
        }
        if !self.flights.is_empty() || self.region < self.pending.len() {
            return Ok(Progress::Pending);
        }
        self.done.send_replace(true);
        Ok(Progress::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn boundary() -> impl Strategy<Value = u64> {
        prop_oneof![
            4 => prop::sample::select(vec![0, 1, 4095, 4096, 4097, CHUNK - 4096, CHUNK - 1, CHUNK, CHUNK + 1, CHUNK + 4096, 2 * CHUNK, u64::MAX - 4095, u64::MAX]),
            1 => any::<u64>(),
        ]
    }

    proptest! {
        #[test]
        fn peer_reads_stay_within_one_ram_region(offset in boundary(), len in boundary()) {
            let region = |offset, base_host_virt_addr, pmem_id| GuestRegion {
                base_host_virt_addr, offset, pmem_id, guest_phys_addr: None,
                page_size: 4096, size: CHUNK as usize,
            };
            let regions = [
                region(0, 0x400000, None),
                region(CHUNK, 0x100000, None),
                region(2 * CHUNK, 0x800000, Some("disk".into())),
            ];
            let end = u128::from(offset) + u128::from(len);
            let expected = if len == 0 || (offset | len) & 4095 != 0 {
                None
            } else if end <= u128::from(CHUNK) {
                Some(0x400000 + offset)
            } else if offset >= CHUNK && end <= u128::from(2 * CHUNK) {
                Some(0x100000 + offset - CHUNK)
            } else { None };
            prop_assert_eq!(translate(&regions, offset, len, 4096), expected);
        }
    }
}
