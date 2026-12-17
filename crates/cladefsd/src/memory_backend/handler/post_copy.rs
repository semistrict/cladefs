// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Volatile RAM hand-over. The trusted VM manager keeps the source paused.
//! Read outside its fault loop: reading a cold source page can itself fault.
//! Only the destination's fault loop installs bytes, so a background transfer
//! cannot race a fault and overwrite a subsequent store from the guest.

use super::*;
use crate::peers;
use crate::peers::proto::{RamRegion, ReadGuestRamRequest, ReadGuestRamResponse};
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
        .map(|r| RamRegion {
            offset: r.offset,
            size: r.size as u64,
            guest_phys_addr: r.guest_phys_addr,
        })
        .collect()
}

fn ram(vm: &Vm) -> Vec<GuestRegion> {
    vm.regions.iter().filter(|r| !r.is_window()).map(|r| r.described.clone()).collect()
}

/// One export per connected VM, removed with its LiveGuard. A ticket can only
/// be redeemed by the first receiving backend, even if a load is retried.
#[derive(Default)]
pub(super) struct Exports {
    active: Mutex<HashMap<Ticket, Arc<Source>>>,
}

struct Backend {
    tenant: u64,
    regions: Vec<GuestRegion>,
    guest: Arc<dyn GuestMemory>,
}

struct Source {
    backend: Arc<Backend>,
    receiver: OnceLock<Ticket>,
    busy: Arc<tokio::sync::Semaphore>,
}

#[derive(Clone)]
pub(super) struct Endpoint {
    backend: Arc<Backend>,
    incoming: Option<(Ticket, tokio::sync::watch::Receiver<bool>)>,
}

impl Endpoint {
    pub(super) fn new(vm: &Vm) -> Self {
        Self {
            backend: Arc::new(Backend {
                tenant: vm.memory().embedded.id().tenant,
                regions: ram(vm),
                guest: vm.guest.clone(),
            }),
            incoming: vm.incoming.as_ref().map(|i| {
                (
                    i.request.transfer.as_slice().try_into().expect("validated ticket"),
                    i.done.subscribe(),
                )
            }),
        }
    }
}

impl LiveBackends {
    pub(crate) fn start_copy(&self, path: &std::path::Path) -> Result<Vec<u8>, Errno> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let endpoint = &entries.get(path).ok_or(Errno::ENOENT)?.endpoint;
        if endpoint.incoming.as_ref().is_some_and(|(_, done)| !*done.borrow()) {
            return Err(Errno::EBUSY);
        }
        let mut active = self.exports.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((key, _)) =
            active.iter().find(|(_, s)| Arc::ptr_eq(&s.backend, &endpoint.backend))
        {
            return Ok(key.to_vec());
        }
        // A capability for a real paused VMM, outside the simulation.
        let ticket: Ticket = rand::random();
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

    pub(super) fn revoke(&self, endpoint: &Endpoint) {
        self.exports
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, s| !Arc::ptr_eq(&s.backend, &endpoint.backend));
    }

    pub(crate) fn end_copy(&self, path: &std::path::Path, key: &[u8]) -> Result<(), Errno> {
        let live = self.get(path).ok_or(Errno::ENOENT)?;
        let ticket: Ticket = key.try_into().map_err(|_| Errno::EINVAL)?;
        let mut active = self.exports.active.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(source) = active.get(&ticket) else {
            // A lost revoke response can be retried, but never acknowledge
            // an old ticket if a different export of this VM is still live.
            return if active.values().any(|s| Arc::ptr_eq(&s.backend, &live.endpoint.backend)) {
                Err(Errno::ESTALE)
            } else {
                Ok(())
            };
        };
        if !Arc::ptr_eq(&source.backend, &live.endpoint.backend) {
            return Err(Errno::ESTALE);
        }
        let _idle =
            source.busy.clone().try_acquire_many_owned(READS as u32).map_err(|_| Errno::EBUSY)?;
        active.remove(&ticket);
        Ok(())
    }

    pub(crate) async fn wait_copy(&self, path: &std::path::Path, key: &[u8]) -> Result<(), Errno> {
        let live = self.get(path).ok_or(Errno::ENOENT)?;
        let (ticket, mut done) = live.endpoint.incoming.ok_or(Errno::ESTALE)?;
        if ticket != key {
            return Err(Errno::ESTALE);
        }
        done.wait_for(|v| *v).await.map(|_| ()).map_err(|_| Errno::EIO)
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
            (s.backend.guest.clone(), addr, guard)
        };
        crate::run::off_the_runtime(move || {
            let _guard = guard;
            let mut data = vec![0; req.length as usize];
            guest.read(addr, &mut data).map_err(|_| Status::unavailable("reading paused RAM"))?;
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

pub(super) struct Incoming {
    client: peers::Client,
    _channel: peers::PeerChannel,
    request: ReadGuestRamRequest,
    pending: Vec<Pending>,
    flights: Vec<Flight>,
    region: usize,
    done: tokio::sync::watch::Sender<bool>,
}

impl Incoming {
    pub(super) fn connect(vm: &Vm, source: (String, Vec<u8>)) -> Result<Self, String> {
        let (peer, transfer) = source;
        let daemon = vm.tenant.daemon();
        let (client, channel) = peers::client_on(daemon, &peer)?;
        let (done, _) = tokio::sync::watch::channel(false);
        let mut incoming = Self {
            client,
            _channel: channel,
            request: ReadGuestRamRequest {
                transfer,
                // Bind the capability to one UFFD session outside the simulation.
                receiver: rand::random::<Ticket>().to_vec(),
                tenant: vm.memory().embedded.id().tenant,
                site: peers::site_on(daemon).to_owned(),
                layout: layout(&ram(vm)),
                offset: 0,
                length: 0,
            },
            flights: Vec::with_capacity(READS - 1),
            pending: vm
                .regions
                .iter()
                .map(|r| Pending {
                    copied: vec![
                        false;
                        if r.is_window() {
                            0
                        } else {
                            r.described.size.div_ceil(CHUNK as usize)
                        }
                    ],
                    cursor: 0,
                })
                .collect(),
            region: 0,
            done,
        };
        // The dedicated userfaultfd thread runs outside the simulation.
        vm.runtime.block_on(Self::fetch(incoming.client.clone(), incoming.request.clone()))?;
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
}

impl Vm {
    /// Demand and background paths share a single installer. A copied chunk
    /// never consults the peer again, even if the guest discards a page.
    pub(super) fn pull_ram(&mut self, index: usize, offset: u64) -> Result<bool, String> {
        let chunk = (offset / CHUNK) as usize;
        let Some(incoming) = &mut self.incoming else { return Ok(false) };
        if incoming.pending[index].copied[chunk] {
            return Ok(false);
        }
        let start = chunk as u64 * CHUNK;
        let r = &self.regions[index].described;
        // Join an outstanding read rather than issue a second one. No
        // pending response can overwrite a write made after this fault.
        let bytes = if let Some(i) =
            incoming.flights.iter().position(|f| (f.index, f.start) == (index, start))
        {
            incoming
                .flights
                .swap_remove(i)
                .reply
                .blocking_recv()
                .map_err(|_| "post-copy read cancelled".to_owned())??
        } else {
            // Only the userfaultfd thread blocks here, outside the simulation.
            self.runtime.block_on(post_copy::Incoming::fetch(
                incoming.client.clone(),
                incoming.request_for(r, start),
            ))?
        };
        self.install_ram(index, start, &bytes)?;
        Ok(true)
    }

    fn install_ram(&mut self, index: usize, start: u64, bytes: &[u8]) -> Result<(), String> {
        let chunk = (start / CHUNK) as usize;
        let len = bytes.len() as u64;
        let address = self.regions[index].described.base_host_virt_addr + start;
        // Register each materialized node before ordinary faults can remap
        // over private pages. Missing pages after a discard read as zeros
        // from the fresh destination image until the next explicit persist.
        let first = self.node_of(index, start);
        let last = self.node_of(index, start + len - 1);
        let nodes = self.regions[index].nodes_mut().expect("guest RAM");
        for node in first..=last {
            nodes.entry(node).or_default();
        }
        // Keep untouched memory on the shared zero page. Coalesce contiguous
        // runs so entirely empty chunks take only one ioctl.
        let page = page_size() as usize;
        let mut pages = bytes.chunks_exact(page).map(|p| p.iter().all(|&b| b == 0)).peekable();
        let mut pos = 0;
        while let Some(zero) = pages.next() {
            let begin = pos;
            pos += page;
            while pages.next_if_eq(&zero).is_some() {
                pos += page;
            }
            let addr = address + begin as u64;
            if zero {
                self.uffd().zero(addr, (pos - begin) as u64)
            } else {
                self.uffd().copy(addr, &bytes[begin..pos], false)
            }
            .map_err(|err| format!("installing RAM: {err}"))?;
        }
        self.incoming.as_mut().expect("one installer").pending[index].copied[chunk] = true;
        Ok(())
    }

    pub(super) fn advance_copy(&mut self) -> Result<bool, String> {
        let Some(incoming) = &mut self.incoming else { return Ok(false) };
        // Never wait for speculative network I/O in the fault loop. The
        // bell wakes an idle guest, so even a paused target drains cold RAM.
        while incoming.flights.len() < READS - 1 {
            let Some((index, start)) = incoming.next() else { break };
            let request = incoming.request_for(&self.regions[index].described, start);
            let client = incoming.client.clone();
            let bell = self.bell.clone();
            let (mut tx, reply) = tokio::sync::oneshot::channel();
            self.runtime.spawn(async move {
                tokio::select! {
                    _ = tx.closed() => (),
                    response = Incoming::fetch(client, request) => {
                        if tx.send(response).is_ok() {
                            bell.ring();
                        }
                    }
                }
            });
            incoming.flights.push(Flight { index, start, reply });
        }
        for (i, flight) in incoming.flights.iter_mut().enumerate() {
            use tokio::sync::oneshot::error::TryRecvError;
            match flight.reply.try_recv() {
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Closed) => return Err("post-copy read cancelled".into()),
                Ok(result) => {
                    let flight = incoming.flights.swap_remove(i);
                    self.install_ram(flight.index, flight.start, &result?)?;
                    return Ok(true);
                }
            }
        }
        if !incoming.flights.is_empty() {
            return Ok(false);
        }
        incoming.done.send_replace(true);
        self.incoming = None;
        Ok(false)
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
