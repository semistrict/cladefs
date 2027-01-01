// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Unified simulated cluster lifecycle, network cuts, seeded buckets, and daemon boot/teardown.
//!
//! Replaces the old `madsim/world.rs` split (`World::Seeded` vs `World::Fuzz`) with a single
//! instance-scoped [`Cluster`] that owns its daemon registry, fenced-host set,
//! network `Cuts`, and bucket scheduler — zero process-global state leaks across fuzz iterations.

use super::config::{BucketFaultLevel, ClusterConfig};
use super::coverage_guards::BucketBackend;
use bucket_cell::layout::CellId;
use bucket_cell::object_bucket::{GCS_REWRITE_EVERY, ObjectBucket};
use cladefs::cladefsd::Daemon;
use cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient;
use cladefs_core::config::{ByteSize, Config, DiskEntryConfig, PlacementSpec, RatchetPolicy};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

/// Control API TCP port on each simulated host.
pub const CONTROL: u16 = 7000;
/// Peer service TCP port on each simulated host.
pub const PEERS: u16 = 7001;
/// Simulated GCS gRPC server address (its own node, never killed).
pub const GCS_ADDRESS: &str = "10.0.0.102:443";
/// Simulated harness node IP for GCS worlds.
pub const HARNESS_IP: &str = "10.0.0.103";
/// Host roots base path on the simulated `host_fs` disk.
pub const ROOTS: &str = "/hosts";
/// How often the bucket gate dispatches a waiting request.
pub const SCHEDULED_EVERY: Duration = Duration::from_micros(200);
/// Default bucket fault odds for seeded attrition runs.
pub const ODDS: bucket_cell::faults::Odds = bucket_cell::faults::Odds {
    fail_before: 0.05,
    fail_after: 0.05,
    out_of_reach: 0.01,
    out_for: Duration::from_millis(500),
};
/// Default host disk fault odds.
pub const DISK_FAULTS: host_fs::faults::Odds = host_fs::faults::Odds { fail: 0.002, reads: 0.002 };
/// The odds `Op::DiskFault { io_faults }` sets: a schedule is short, and at [`DISK_FAULTS`], which
/// suit the long scenarios, one in seventeen met a failed call at all (board 19684).
pub const SCHEDULE_DISK_FAULTS: host_fs::faults::Odds =
    host_fs::faults::Odds { fail: 0.03, reads: 0.03 };
/// The mid-syscall crash cuts `Op::DiskFault { crash_cut }` arms: often enough that a few commits
/// under them meet one, few enough that a schedule goes on past them.
pub const CRASH_CUTS: host_fs::faults::CrashCut = host_fs::faults::CrashCut {
    nodes: Vec::new(),
    crash_odds: 0.02,
    yield_odds: 0.05,
    max_crashes: 3,
    cooldown: Duration::from_secs(3),
};
/// How long a host's control API may take to come up across disk-faulted boot retries + BUGGIFY.
pub const STARTED_WITHIN: Duration = Duration::from_secs(60);
/// Maximum time a fuzz schedule waits for a control API / guest connection.
pub const FUZZ_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Message logged when a simulated daemon boot fails and triggers supervised restart.
const BOOT_FAILED: &str = "the daemon's boot failed";

pub fn host_ip(host: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 0, host))
}

pub fn control(host: u8) -> SocketAddr {
    SocketAddr::new(host_ip(host), CONTROL)
}

pub fn peer(host: u8) -> SocketAddr {
    SocketAddr::new(host_ip(host), PEERS)
}

/// The peer address of `host` by its name, as its peers may know it while it knows itself by
/// [`peer`].
pub fn peer_by_name(host: u8) -> String {
    let name = format!("host{host}.sim");
    madsim::net::NetSim::current().add_dns_record(&name, host_ip(host));
    format!("{name}:{PEERS}")
}

/// Which of the first `count` hosts is known to a peer as `addr`.
pub fn host_at(addr: &str, count: u8) -> Option<u8> {
    (1..=count).find(|&host| peer(host).to_string() == addr || peer_by_name(host) == addr)
}

pub fn master_key() -> String {
    "ab".repeat(32)
}

/// What `metadata.json` said of a bucket that builds of storage version `storage` alone wrote.
pub fn metadata_at(storage: u32) -> Vec<u8> {
    bucket_cell::metadata::Metadata::at(storage).encode().unwrap()
}

/// Holds a booted host to its bucket's storage version (doc-28): it writes one the bucket was
/// ratcheted to, and so says it may hold objects of. A bucket out of reach says nothing.
async fn check_booted_storage(ip: IpAddr, home: &ObjectBucket) {
    let writes = bucket_cell::Bucket::ratchet(home).storage();
    if let Ok(metadata) = bucket_cell::gates::metadata(home).await {
        let metadata = metadata.expect("a booted host's bucket is formatted");
        assert!(
            writes <= metadata.storage && metadata.storage_versions.contains(&writes),
            "host at {ip} booted writing storage {writes}, its bucket's metadata {metadata:?}"
        );
    }
}

/// Reference-counted network cuts on `madsim::net::NetSim` so overlapping fault windows never
/// prematurely mend each other's cuts (board 18667).
#[derive(Clone, Default)]
pub struct Cuts(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    clogs: BTreeMap<Clog, usize>,
    heals: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Clog {
    Link(madsim::task::NodeId, madsim::task::NodeId),
    In(madsim::task::NodeId),
    Out(madsim::task::NodeId),
}

impl Clog {
    fn set(self, sim: &madsim::net::NetSim, clogged: bool) {
        match (self, clogged) {
            (Clog::Link(from, to), true) => sim.clog_link(from, to),
            (Clog::Link(from, to), false) => sim.unclog_link(from, to),
            (Clog::In(node), true) => sim.clog_node_in(node),
            (Clog::In(node), false) => sim.unclog_node_in(node),
            (Clog::Out(node), true) => sim.clog_node_out(node),
            (Clog::Out(node), false) => sim.unclog_node_out(node),
        }
    }
}

#[must_use = "a cut is mended as its hold drops"]
pub struct Cut {
    cuts: Cuts,
    sim: Arc<madsim::net::NetSim>,
    clogs: Vec<Clog>,
    heals: u64,
}

impl Cuts {
    pub fn link(&self, from: madsim::task::NodeId, to: madsim::task::NodeId) -> Cut {
        self.cut(vec![Clog::Link(from, to)])
    }

    pub fn both_ways(&self, a: madsim::task::NodeId, b: madsim::task::NodeId) -> Cut {
        self.cut(vec![Clog::Link(a, b), Clog::Link(b, a)])
    }

    pub fn node_in(&self, node: madsim::task::NodeId) -> Cut {
        self.cut(vec![Clog::In(node)])
    }

    pub fn node_out(&self, node: madsim::task::NodeId) -> Cut {
        self.cut(vec![Clog::Out(node)])
    }

    pub fn node(&self, node: madsim::task::NodeId) -> Cut {
        self.cut(vec![Clog::In(node), Clog::Out(node)])
    }

    fn cut(&self, clogs: Vec<Clog>) -> Cut {
        let sim = madsim::net::NetSim::current();
        let mut held = self.0.lock().unwrap();
        for &clog in &clogs {
            let holds = held.clogs.entry(clog).or_insert(0);
            if *holds == 0 {
                clog.set(&sim, true);
            }
            *holds += 1;
        }
        Cut { cuts: self.clone(), sim, clogs, heals: held.heals }
    }

    pub fn mend_all(&self, nodes: &[madsim::task::NodeId]) {
        let sim = madsim::net::NetSim::current();
        let mut held = self.0.lock().unwrap();
        held.clogs.clear();
        held.heals += 1;
        for &node in nodes {
            sim.unclog_node(node);
            for &other in nodes {
                sim.unclog_link(node, other);
            }
        }
    }
}

impl Drop for Cut {
    fn drop(&mut self) {
        let mut held = self.cuts.0.lock().unwrap();
        if held.heals != self.heals {
            return;
        }
        for clog in std::mem::take(&mut self.clogs) {
            let std::collections::btree_map::Entry::Occupied(mut holds) = held.clogs.entry(clog)
            else {
                unreachable!("a cut held is counted: {clog:?}");
            };
            *holds.get_mut() -= 1;
            if *holds.get() == 0 {
                holds.remove();
                clog.set(&self.sim, false);
            }
        }
    }
}

/// Per-cluster registry of daemons and fenced nodes (no process-global statics).
#[derive(Default)]
pub struct ClusterState {
    daemons: Mutex<HashMap<u8, Arc<Daemon>>>,
    fenced: Mutex<BTreeSet<madsim::task::NodeId>>,
    boots: Mutex<Boots>,
    cut_short: Mutex<BTreeMap<(u8, CellId), bool>>,
    /// Current per-boot ID of each host's registered daemon (or last known while down).
    incarnations: Mutex<BTreeMap<u8, u64>>,
    /// All prior boot IDs ever registered on each host so crashes mid-boot are never missed.
    past_incarnations: Mutex<BTreeMap<u8, BTreeSet<u64>>>,
}

/// How often each host began to boot, which hosts' next boot the harness asked for, and which
/// booted unasked: a host whose process died of itself (a disk crash cut, a failed boot), started
/// again by its supervisor.
#[derive(Default)]
struct Boots {
    begun: HashMap<u8, u64>,
    asked: BTreeSet<u8>,
    unasked: BTreeSet<u8>,
}

impl ClusterState {
    /// The harness starts `host`: its next boot is asked for.
    pub fn ask_boot(&self, host: u8) {
        let mut boots = self.boots.lock().unwrap();
        boots.asked.insert(host);
        boots.unasked.remove(&host);
    }

    /// Whether `host` booted unasked since the last call or start of the harness's.
    pub fn take_unasked_boot(&self, host: u8) -> bool {
        self.boots.lock().unwrap().unasked.remove(&host)
    }

    pub fn register(&self, host: u8, daemon: Arc<Daemon>) {
        let mut boots = self.boots.lock().unwrap();
        *boots.begun.entry(host).or_default() += 1;
        if !boots.asked.remove(&host) {
            boots.unasked.insert(host);
        }
        drop(boots);
        let next_id = daemon.boot_id();
        let prev_daemon = self.daemons.lock().unwrap().insert(host, daemon);
        let prev_known = self.incarnations.lock().unwrap().insert(host, next_id);
        let mut past = self.past_incarnations.lock().unwrap();
        if let Some(prev) = prev_daemon.map(|d| d.boot_id()).filter(|&id| id != next_id) {
            past.entry(host).or_default().insert(prev);
        }
        if let Some(prev) = prev_known.filter(|&id| id != next_id) {
            past.entry(host).or_default().insert(prev);
        }
    }

    /// The per-boot incarnation of `host`'s current daemon (available as soon as the daemon is
    /// constructed, before `ephemeral_host::open_on`), or the last known one while down.
    pub fn incarnation(&self, host: u8) -> Option<u64> {
        if let Some(daemon) = self.daemon(host) {
            let id = daemon.boot_id();
            self.incarnations.lock().unwrap().insert(host, id);
            return Some(id);
        }
        self.incarnations.lock().unwrap().get(&host).copied()
    }

    /// Prior boot IDs ever registered on `host` before its current daemon.
    pub fn past_incarnations(&self, host: u8) -> BTreeSet<u64> {
        self.past_incarnations.lock().unwrap().get(&host).cloned().unwrap_or_default()
    }

    pub fn daemon(&self, host: u8) -> Option<Arc<Daemon>> {
        self.daemons.lock().unwrap().get(&host).cloned()
    }

    /// How often `host`'s daemon has begun to boot.
    pub fn boots(&self, host: u8) -> u64 {
        self.boots.lock().unwrap().begun.get(&host).copied().unwrap_or(0)
    }

    pub fn forget(&self, host: u8) {
        let prev_daemon = self.daemons.lock().unwrap().remove(&host);
        let prev_known = self.incarnations.lock().unwrap().remove(&host);
        let mut past = self.past_incarnations.lock().unwrap();
        if let Some(prev) = prev_daemon.map(|d| d.boot_id()) {
            past.entry(host).or_default().insert(prev);
        }
        if let Some(prev) = prev_known {
            past.entry(host).or_default().insert(prev);
        }
    }

    /// `host`, down and forgotten, lost its disk, its incarnation with it.
    pub fn disk_lost(&self, host: u8) {
        self.incarnations.lock().unwrap().remove(&host);
        self.cut_short.lock().unwrap().retain(|&(of, _), _| of != host);
    }

    pub fn is_fenced(&self, node: madsim::task::NodeId) -> bool {
        self.fenced.lock().unwrap().contains(&node)
    }

    pub fn fence(&self, node: madsim::task::NodeId) {
        self.fenced.lock().unwrap().insert(node);
    }

    pub fn unfence(&self, node: madsim::task::NodeId) {
        self.fenced.lock().unwrap().remove(&node);
    }

    /// The cells whose making a crash of their host cut short, as each boot found their directories
    /// ([`cells_marked`]), but for those of a disk lost since; and whether the crash left of their
    /// `unmade` marker its name alone.
    pub fn cut_short(&self) -> BTreeMap<(u8, CellId), bool> {
        self.cut_short.lock().unwrap().clone()
    }

    /// Notes the makings that a crash cut short on the disk of `host`, which `node` boots.
    fn note_cut_short(&self, host: u8, node: madsim::task::NodeId) {
        let mut cut_short = self.cut_short.lock().unwrap();
        for (cell, len) in cells_marked(node, "unmade") {
            *cut_short.entry((host, cell)).or_default() |= len == 0;
        }
    }
}

/// The cell that `dir` is a directory of on its daemon's disks, as its path names it: any copy's.
pub fn cell_named(dir: &Path) -> Option<CellId> {
    let tenant = dir.parent()?;
    (tenant.parent()?.file_name()? == "cells").then_some(())?;
    let name = |dir: &Path| dir.file_name()?.to_str().map(str::to_owned);
    let name_of_cell = name(dir)?;
    let copy = cladefs_core::copies::parse(&name_of_cell).map(|(cell, _)| cell);
    let id = copy.or_else(|| base32_id::parse_padded(&name_of_cell))?;
    Some(CellId { tenant: base32_id::parse_padded(&name(tenant)?)?, id })
}

/// The cell that `dir` is a `.removing-<CELL>.<COPY>` local-only removal directory of.
pub fn removing_cell_named(dir: &Path) -> Option<CellId> {
    let tenant = dir.parent()?;
    (tenant.parent()?.file_name()? == "cells").then_some(())?;
    let name = |dir: &Path| dir.file_name()?.to_str().map(str::to_owned);
    let name_of_cell = name(dir)?;
    let rest = name_of_cell.strip_prefix(".removing-")?;
    let (id, _) = cladefs_core::copies::parse(rest)?;
    Some(CellId { tenant: base32_id::parse_padded(&name(tenant)?)?, id })
}

/// The cells that have a directory on `node`'s disk.
pub fn cells_on(node: madsim::task::NodeId) -> BTreeSet<CellId> {
    let dirs = host_fs::walk_disk(node).into_iter().filter(|(_, stat)| stat.dir);
    dirs.filter_map(|(dir, _)| cell_named(&dir)).collect()
}

/// Those of [`cells_on`] with a directory that has the file `marker`; and its length, of the
/// last such directory.
pub fn cells_marked(node: madsim::task::NodeId, marker: &str) -> BTreeMap<CellId, u64> {
    let files = host_fs::walk_disk(node).into_iter();
    let marked = files.filter(|(path, _)| path.ends_with(marker));
    marked.filter_map(|(path, stat)| Some((cell_named(path.parent()?)?, stat.len))).collect()
}

/// Those of [`cells_on`] with a directory whose removal began, and is past its point of no return,
/// or whose making has just begun: described by a tombstone, or by nothing, whatever else they hold.
pub fn cells_half_removed(node: madsim::task::NodeId) -> BTreeSet<CellId> {
    let disk = host_fs::walk_disk(node);
    disk.iter()
        .filter(|(_, stat)| stat.dir)
        .filter_map(|(dir, _)| {
            if let Some(cell) = removing_cell_named(dir) {
                return Some(cell);
            }
            let cell = cell_named(dir)?;
            let has = |name| disk.contains_key(&dir.join(name));
            let half = has("store.deleted") || (!has("store") && !has("unmade"));
            half.then_some(cell)
        })
        .collect()
}

/// The directories of `cell` on the disks of the host `node`: the cell itself, and the copies that a
/// hand-over staged or left there.
pub fn dirs_of(node: madsim::task::NodeId, cell: CellId) -> Vec<PathBuf> {
    let tenant = base32_id::Padded(cell.tenant).to_string();
    let unnamed = base32_id::Padded(cell.id).to_string();
    let named = |path: &Path| {
        let part = |path: Option<&Path>| Some(path?.file_name()?.to_str()?.to_owned());
        let of_tenant = part(path.parent()).is_some_and(|name| name == tenant)
            && part(path.parent().and_then(Path::parent)).is_some_and(|name| name == "cells");
        let name = part(Some(path)).unwrap_or_default();
        let copy = cladefs_core::copies::parse(&name);
        of_tenant && (name == unnamed || copy.is_some_and(|(id, _)| id == cell.id))
    };
    let disk = host_fs::walk_disk(node).into_keys();
    disk.filter(|path| named(path)).map(|path| Path::new("/").join(path)).collect()
}

/// One self-contained simulated cluster of 2..=4 hosts, a manager node, optional GCS & collector
/// nodes, and clean RAII teardown so repeated coverage-guided runs share one process cleanly.
pub struct Cluster {
    pub config: ClusterConfig,
    pub state: Arc<ClusterState>,
    pub bucket: Arc<ObjectBucket>,
    pub faults: Arc<bucket_cell::faults::Gate>,
    pub objects: Option<Arc<object_store::memory::InMemory>>,
    pub cuts: Cuts,
    pub host_nodes: Vec<madsim::task::NodeId>,
    pub host_roots: Vec<PathBuf>,
    pub manager: madsim::task::NodeId,
    pub collector: madsim::task::NodeId,
    pub gcs_node: Option<madsim::task::NodeId>,
    pub gcs_server: Option<Arc<bucket_cell::gcs_server::GcsServer>>,
    pub extra_nodes: Vec<madsim::task::NodeId>,
    pub background: Vec<madsim::task::AbortHandle>,
    /// The collector sweeping beside the schedule, if one does ([`Self::stop_collecting`]).
    collecting: Option<madsim::task::AbortHandle>,
    pub down_hosts: BTreeSet<u8>,
    pub lost_ephemeral_incarnations: BTreeSet<u64>,
}

impl Cluster {
    /// Boots a fresh simulated cluster according to `config`.
    pub async fn boot(config: ClusterConfig) -> Self {
        let _ = cladefs::cladefsd::logging::to_stderr();
        let initial_odds = super::config::odds(config.initial_bucket_faults);
        let mut background = Vec::new();

        let (bucket, faults, objects, gcs) = match config.bucket {
            BucketBackend::InMemory => {
                let objs = Arc::new(object_store::memory::InMemory::new());
                let (b, g, sched) =
                    seeded_bucket_with_scheduler(objs.clone(), initial_odds, Duration::ZERO);
                background.push(sched);
                (b, g, Some(objs), None)
            }
            BucketBackend::InMemorySpaced => {
                let objs = Arc::new(object_store::memory::InMemory::new());
                let (b, g, sched) =
                    seeded_bucket_with_scheduler(objs.clone(), initial_odds, GCS_REWRITE_EVERY);
                background.push(sched);
                (b, g, Some(objs), None)
            }
            BucketBackend::GcsRegional | BucketBackend::GcsZonal => {
                let layout = super::coverage_guards::gcs_layout(config.bucket).unwrap();
                let server =
                    Arc::new(bucket_cell::gcs_server::GcsServer::new(&[("cells", layout)]));
                let address: SocketAddr = GCS_ADDRESS.parse().unwrap();
                server.at(address);
                let serving = server.clone();
                let node = madsim::runtime::Handle::current()
                    .create_node()
                    .name("gcs")
                    .ip(address.ip())
                    .init(move || serving.serving())
                    .build();
                let gate =
                    Arc::new(bucket_cell::faults::Gate::new(madsim::rand::random(), initial_odds));
                let sched =
                    madsim::task::spawn(gate.clone().schedule(SCHEDULED_EVERY)).abort_handle();
                background.push(sched);
                server.gate("cells", gate.clone());
                let b = Arc::new(server.reached("cells", ""));
                (b, gate, None, Some((node.id(), server)))
            }
        };

        let (gcs_node, gcs_server) = gcs.unzip();

        let manager = madsim::runtime::Handle::current()
            .create_node()
            .name("sim-manager")
            .ip(host_ip(100))
            .build()
            .id();

        // Before any host boots; on `manager`, whose address reaches a GCS bucket.
        if let Some(storage) = config.initial_storage {
            faults.set(bucket_cell::faults::Odds::NONE);
            let left = bucket.clone();
            let leaving = async move {
                let key = bucket_cell::layout::METADATA;
                let made = bucket_cell::bucket::create(&*left, key, metadata_at(storage)).await;
                let first = matches!(made.unwrap(), bucket_cell::bucket::Created::Created(_));
                assert!(first, "the metadata is there before any host");
            };
            Self::node_handle(manager).spawn(leaving).await.unwrap();
            faults.set(initial_odds);
        }

        if config.nvme_latency {
            host_fs::faults::set_latency(host_fs::faults::Latency::NVME);
        }

        let state = Arc::new(ClusterState::default());
        let host_count = config.host_count.clamp(2, 4);
        let mut host_nodes = Vec::with_capacity(usize::from(host_count));
        let mut host_roots = Vec::with_capacity(usize::from(host_count));

        for host in 1..=host_count {
            let root = Path::new("/sim-hosts").join(format!("host{host}"));
            let root_init = root.clone();
            let bucket_init = bucket.clone();
            let state_init = state.clone();
            state.ask_boot(host);
            let seat = HostSeat::of(host, &config);
            let node = node_local::build_node(
                |b| b.name(format!("host{host}")).ip(host_ip(host)),
                move || {
                    let root = root_init.clone();
                    let bucket = bucket_init.clone();
                    let state = state_init.clone();
                    let seat = seat.clone();
                    async move {
                        boot_cluster_host(seat, &root, bucket, config, state).await;
                    }
                },
            );
            host_nodes.push(node.id());
            host_roots.push(root);
        }

        let collector_bucket = bucket.clone();
        let collector = node_local::build_node(
            |b| b.name("sim-collector").ip("10.0.0.101".parse().unwrap()),
            move || {
                let bucket = collector_bucket.clone();
                async move {
                    let vars = [
                        ("CLADEFSD_BUCKET", "memory:///cells".to_owned()),
                        ("CLADEFSD_TOKEN", "1000".to_owned()),
                        ("CLADEFS_MASTER_KEY", master_key()),
                    ];
                    node_local::env::set_vars(vars);
                    let daemon = Daemon::new();
                    daemon.use_bucket(bucket);
                    std::future::pending::<()>().await;
                }
            },
        )
        .id();

        let mut collecting = None;
        if config.background_collector {
            let bg_bucket = bucket.clone();
            let col_handle = Self::node_handle(collector);
            let task = col_handle.spawn(async move {
                for holder in 1..=u64::MAX {
                    let pause = Duration::from_millis(madsim::rand::Rng::gen_range(
                        &mut madsim::rand::thread_rng(),
                        150..800,
                    ));
                    madsim::time::sleep(pause).await;
                    let mut gc = bucket_cell::collector::Collector::new();
                    // A pass a faulty bucket failed leaves its garbage to the next: what is never
                    // collected, the quiet pass after the heal finds.
                    let _ = gc.collect(&*bg_bucket, holder).await;
                }
            });
            collecting = Some(task.abort_handle());
        }

        Self {
            config,
            state,
            bucket,
            faults,
            objects,
            cuts: Cuts::default(),
            host_nodes,
            host_roots,
            manager,
            collector,
            gcs_node,
            gcs_server,
            extra_nodes: Vec::new(),
            background,
            collecting,
            down_hosts: BTreeSet::new(),
            lost_ephemeral_incarnations: BTreeSet::new(),
        }
    }

    pub fn node_handle(id: madsim::task::NodeId) -> madsim::runtime::NodeHandle {
        madsim::runtime::Handle::current()
            .get_node(id)
            .expect("simulated node must remain registered")
    }

    pub fn host_node(&self, host: u8) -> madsim::task::NodeId {
        self.host_nodes[usize::from(host - 1)]
    }

    pub fn manager_handle(&self) -> madsim::runtime::NodeHandle {
        Self::node_handle(self.manager)
    }

    pub fn collector_handle(&self) -> madsim::runtime::NodeHandle {
        Self::node_handle(self.collector)
    }

    pub fn all_reachable_nodes(&self) -> Vec<madsim::task::NodeId> {
        self.host_nodes
            .iter()
            .copied()
            .chain([self.manager, self.collector])
            .chain(self.gcs_node)
            .collect()
    }

    /// Connects to host `host`'s control API (waiting until serving up to `FUZZ_CONNECT_TIMEOUT`).
    pub async fn connect(
        &self,
        host: u8,
    ) -> Result<CladefsdClient<tonic::transport::Channel>, String> {
        let poll = Duration::from_millis(25);
        let attempts = (FUZZ_CONNECT_TIMEOUT.as_millis() / poll.as_millis()).max(1);
        let mut last = None;
        for _ in 0..attempts {
            match cladefs::cladefsd::control::connect(control(host)).await {
                Ok(cli) => return Ok(cli),
                Err(err) => last = Some(err),
            }
            madsim::time::sleep(poll).await;
        }
        Err(format!("host {host}'s control API never answered: {last:?}"))
    }

    /// Connects an in-memory guest directly to host `host`'s serving daemon (running on `host`'s
    /// MadSim node so `host_fs` / `node_local` state belongs to that host).
    pub async fn connect_guest(&self, host: u8) -> Result<cladefs::cladefsd::guest::Guest, String> {
        let poll = Duration::from_millis(25);
        let attempts = (FUZZ_CONNECT_TIMEOUT.as_millis() / poll.as_millis()).max(1);
        let node = Self::node_handle(self.host_node(host));
        for _ in 0..attempts {
            if let Some(daemon) = self.state.daemon(host).filter(|d| d.serving()) {
                return node
                    .spawn(async move {
                        cladefs::cladefsd::guest::Guest::connect(&daemon)
                            .map_err(|err| format!("guest connect host {host}: {err}"))
                    })
                    .await
                    .map_err(|join| format!("guest connect host {host} join: {join}"))?;
            }
            madsim::time::sleep(poll).await;
        }
        Err(format!("host {host}'s daemon never became serving"))
    }

    /// Kills host `host`, optionally wiping its local NVMe disk (`host_fs::lose`), and optionally
    /// restarts it immediately. Its per-boot ID ends on any crash.
    pub async fn crash_host(&mut self, host: u8, lose_disk: bool, restart_now: bool) {
        let node = self.host_node(host);
        // Capture the dying boot's ephemeral incarnation before killing it so it can be
        // decommissioned later (ephemeral cells do not survive a crash-restart).
        if let Some(incarnation) = self.state.incarnation(host) {
            self.lost_ephemeral_incarnations.insert(incarnation);
        }
        if !restart_now {
            self.state.fence(node);
        }
        while !node_local::kill(node).await {}
        self.state.forget(host);
        if lose_disk {
            host_fs::lose(node);
            self.state.disk_lost(host);
        }
        if restart_now {
            self.state.unfence(node);
            self.down_hosts.remove(&host);
            self.state.ask_boot(host);
            node_local::start(node);
        } else {
            self.down_hosts.insert(host);
        }
    }

    /// Restarts a previously stopped/down host `host`.
    pub async fn restart_host(&mut self, host: u8) {
        let node = self.host_node(host);
        self.state.unfence(node);
        self.down_hosts.remove(&host);
        // Down still or started again meanwhile, it is killed again by its start.
        let _ = node_local::kill(node).await;
        self.state.forget(host);
        self.state.ask_boot(host);
        node_local::start(node);
    }

    /// Performs a controlled `SIGTERM` daemon drain on `host` (triggering Peer WAL make-before-break
    /// handoff or orphan self-drain), returning whether drain completed cleanly.
    pub async fn drain_host(&self, host: u8, timeout: Duration) -> Result<(), String> {
        let Some(daemon) = self.state.daemon(host) else {
            return Err("host not running".to_owned());
        };
        let node = Self::node_handle(self.host_node(host));
        match node.spawn(async move { daemon.drain(timeout).await }).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(format!("drain failed: {err:?}")),
            Err(join) => Err(format!("drain cancelled: {join}")),
        }
    }

    /// Ratchets the cluster's bucket to `storage` as an operator does, its hosts serving, on
    /// `manager`, whose address reaches a GCS bucket.
    pub async fn ratchet_live(&self, storage: u32) -> Result<(), String> {
        let bucket = self.bucket.clone();
        let ratcheting = self.manager_handle().spawn(async move {
            let ratcheted = bucket_cell::gates::ratchet(&*bucket, storage).await;
            let ratcheted = ratcheted.map_err(|err| format!("ratcheting to {storage}: {err}"))?;
            assert_eq!(ratcheted.to, storage);
            Ok(())
        });
        ratcheting.await.map_err(|join| format!("ratcheting to {storage}: {join}"))?
    }

    /// Heals the network: every cut mended, and no packet lost or slowed ([`Self::lossy`]).
    pub fn heal_network(&self) {
        madsim::net::NetSim::current().update_config(|c| *c = madsim::net::Config::default());
        self.cuts.mend_all(&self.all_reachable_nodes());
    }

    /// Loses `loss` of the packets and slows each by `latency`, until [`Self::heal_network`].
    pub fn lossy(&self, loss: f64, latency: std::ops::Range<Duration>) {
        madsim::net::NetSim::current().update_config(|c| {
            c.packet_loss_rate = loss;
            c.send_latency = latency;
        });
    }

    /// Whether packets are lost, or slowed past a healthy network's latency.
    pub fn is_lossy(&self) -> bool {
        let (mut lossy, healthy) = (false, madsim::net::Config::default());
        madsim::net::NetSim::current().update_config(|c| {
            lossy = c.packet_loss_rate > healthy.packet_loss_rate
                || c.send_latency != healthy.send_latency;
        });
        lossy
    }

    /// Stops the collector that sweeps beside the schedule, wherever its pass is.
    pub fn stop_collecting(&mut self) {
        if let Some(collecting) = self.collecting.take() {
            collecting.abort();
        }
    }

    /// Whether a background collector task is currently running.
    pub fn is_collecting(&self) -> bool {
        self.collecting.is_some()
    }

    /// Arms mid-syscall crash cuts ([`host_fs::faults::CrashCut`]) on every host, or disarms them.
    pub fn arm_crash_cuts(&self, armed: bool) {
        host_fs::faults::set_crash_cut(match armed {
            true => host_fs::faults::CrashCut { nodes: self.host_nodes.clone(), ..CRASH_CUTS },
            false => host_fs::faults::CrashCut::NONE,
        });
    }

    /// Ends every fault of the bucket, the disks and the network. Hosts that are down stay so.
    pub fn heal_faults(&self) {
        self.faults.set(bucket_cell::faults::Odds::NONE);
        host_fs::faults::set(host_fs::faults::Odds::NONE);
        host_fs::faults::set_latency(host_fs::faults::Latency::NONE);
        self.arm_crash_cuts(false);
        self.heal_network();
    }

    /// Cleanly tears down all nodes, aborts background tasks, resets thread-local fault hooks,
    /// and drains `exit_and_restart` supervisor timers so repeated runs in one process leak zero
    /// daemons or sockets.
    pub async fn teardown(mut self) {
        self.heal_faults();
        self.stop_collecting();
        for abort in self.background.drain(..) {
            abort.abort();
        }
        for &node in self
            .host_nodes
            .iter()
            .chain(self.extra_nodes.iter())
            .chain([&self.manager, &self.collector])
            .chain(self.gcs_node.iter())
        {
            self.state.fence(node);
            while !node_local::kill(node).await {}
        }
        for h in 1..=self.config.host_count {
            self.state.forget(h);
        }
        // Advance virtual clock past `exit_and_restart`'s max 10s backoff so stale supervisor
        // timers on runner node 0 observe the bumped generation and exit without leaking.
        madsim::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Where a daemon of the cluster boots: `host`'s own seat, or a shadow's of `host`
/// (`reopening.rs`), at an address of its own and with no peer but itself.
#[derive(Clone, Debug)]
pub struct HostSeat {
    pub host: u8,
    pub ip: IpAddr,
    pub peers: Vec<IpAddr>,
}

impl HostSeat {
    pub fn of(host: u8, config: &ClusterConfig) -> Self {
        let peers = (1..=config.host_count).map(host_ip).collect();
        Self { host, ip: host_ip(host), peers }
    }

    pub fn shadow(host: u8, ip: IpAddr) -> Self {
        Self { host, ip, peers: vec![ip] }
    }
}

pub async fn boot_cluster_host(
    seat: HostSeat,
    root: &Path,
    bucket: Arc<ObjectBucket>,
    config: ClusterConfig,
    state: Arc<ClusterState>,
) {
    let HostSeat { host, ip, peers } = seat;
    node_local::starting();
    if state.is_fenced(madsim::plugin::node()) {
        std::future::pending::<()>().await;
    }
    host_fs::may_block(|| while host_fs::create_dir_all_durably(root).is_err() {});
    // Past its disk's first call, which finds it as the crash left it.
    state.note_cut_short(host, madsim::plugin::node());

    let mut cfg = Config::default();
    cfg.daemon.vm_socket = Some(root.join("vms.sock"));
    cfg.daemon.token = Some(u64::from(host));
    cfg.daemon.control_socket = Some(PathBuf::from(SocketAddr::new(ip, CONTROL).to_string()));
    cfg.daemon.tenants_dir = Some(root.join("tenants"));
    cfg.daemon.events_poll_ms = Some(2000);
    cfg.bucket.url = Some("memory:///cells".to_owned());
    cfg.bucket.zstd_level = Some(if config.compress_segments { 1 } else { 0 });
    cfg.bucket.defer_warm = config.defer_warm;
    cfg.bucket.inline_cleanup = config.inline_cleanup;
    cfg.bucket.ratchet = config.ratchet_policy;
    cfg.memory.bytes = Some(ByteSize(u64::from(config.memory_mib) << 20));

    if config.extra_rw_disks > 0 {
        for idx in 0..=config.extra_rw_disks {
            cfg.disks.push(DiskEntryConfig {
                id: Some(format!("disk-{idx}")),
                path: root.join(format!("disk{idx}")),
                cap: None,
                headroom: None,
                cache_cap: None,
                dirty_budget: None,
                placement: PlacementSpec::ReadWrite,
            });
        }
    } else {
        cfg.disks.push(DiskEntryConfig {
            id: Some("disk-0".to_owned()),
            path: root.to_path_buf(),
            cap: None,
            headroom: None,
            cache_cap: None,
            dirty_budget: None,
            placement: PlacementSpec::ReadWrite,
        });
        for shard in 1..=config.more_cache_shards {
            cfg.disks.push(DiskEntryConfig {
                id: Some(format!("disk-{shard}")),
                path: root.join(format!("cache{shard}")),
                cap: None,
                headroom: None,
                cache_cap: None,
                dirty_budget: None,
                placement: PlacementSpec::Drain,
            });
        }
    }

    cfg.disk.part_cache =
        config.part_cache || config.nvme_part_cache || config.peers || config.more_cache_shards > 0;
    if config.nvme_part_cache {
        cfg.disk.part_cache_dirs = vec![root.join("nvme-part-cache")];
    }
    if config.tight_part_cache {
        cfg.disk.cache_cap = Some(ByteSize(64 << 10));
    }
    if config.ephemeral {
        cfg.disk.ephemeral_journal = Some(root.join("ephemeral"));
    }
    if config.peers {
        cfg.peers.address = Some(SocketAddr::new(ip, PEERS).to_string());
        cfg.peers.peers =
            peers.into_iter().map(|ip| SocketAddr::new(ip, PEERS).to_string()).collect();
        if config.scoped_site {
            cfg.peers.site = Some("site-a".to_owned());
        }
        if config.alternating_zones {
            cfg.peers.zone = Some(format!("zone-{}", host % 2));
        }
        cfg.peers.tls_dir =
            Some(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/peer-tls")));
    }

    node_local::env::set_vars([("CLADEFS_MASTER_KEY", master_key())]);
    let daemon = Daemon::new();
    if config.low_recovery_limit {
        daemon.set_recovery_limit_for_test(super::config::LOW_RECOVERY_LIMIT);
    }
    state.register(host, daemon.clone());
    daemon.use_bucket(bucket.clone());

    // Box `boot_embedded` so its large unoptimized/instrumented future stays off the stack when
    // `node_local::start` restarts a host from inside a simulation step (board 19530).
    if let Err(err) = Box::pin(daemon.boot_embedded(cfg)).await {
        log::debug!("sim: host {host} boot failed, restarting: {err:#}");
        node_local::exit_and_restart();
        std::future::pending::<()>().await;
    }

    // Asked only of a bucket that answers: not a black-holed one, nor one still warming up.
    if !config.defer_warm
        && config.initial_bucket_faults == BucketFaultLevel::Healthy
        && let Some(home) = daemon.home_bucket()
    {
        check_booted_storage(ip, &home).await;
    }
    std::future::pending::<()>().await;
}

/// Creates a seeded bucket whose request gate dispatches waiting requests deterministically and
/// returns `(bucket, gate, scheduler_abort_handle)`.
pub fn seeded_bucket_with_scheduler(
    objects: Arc<object_store::memory::InMemory>,
    odds: bucket_cell::faults::Odds,
    every: Duration,
) -> (Arc<ObjectBucket>, Arc<bucket_cell::faults::Gate>, madsim::task::AbortHandle) {
    let mut seeded = bucket_cell::faults::Seeded::new(objects, madsim::rand::random(), odds);
    let paged = madsim::rand::random::<bool>();
    if paged {
        seeded = seeded.with_list_page(2);
    }
    let seeded = Arc::new(seeded);
    let scheduler = madsim::task::spawn(seeded.gate().schedule(SCHEDULED_EVERY)).abort_handle();
    let backend = Arc::new(bucket_cell::faults::SeededBackend(seeded.clone()));
    let (objects_backend, pages): (
        Arc<dyn object_store::ObjectStore>,
        Option<Arc<dyn object_store::list::PaginatedListStore>>,
    ) = if !every.is_zero() {
        let faults = bucket_cell::faults::Faults::new(Duration::ZERO, None);
        let mut spaced = bucket_cell::faults::Fault::default();
        spaced.rewrite_every = every;
        faults.set(spaced);
        let faulty: Arc<dyn object_store::ObjectStore> =
            Arc::new(bucket_cell::faults::Faulty::new(backend.clone(), faults.clone()));
        let pages = paged.then(|| {
            Arc::new(bucket_cell::faults::FaultyPages::new(
                backend as Arc<dyn object_store::list::PaginatedListStore>,
                faults,
            )) as Arc<dyn object_store::list::PaginatedListStore>
        });
        (faulty, pages)
    } else {
        let pages =
            paged.then(|| backend.clone() as Arc<dyn object_store::list::PaginatedListStore>);
        (backend as Arc<dyn object_store::ObjectStore>, pages)
    };
    let bucket = ObjectBucket::paged(objects_backend, pages, "").rewriting_every(every);
    (Arc::new(bucket), seeded.gate(), scheduler)
}

pub fn seeded_bucket(
    objects: Arc<object_store::memory::InMemory>,
    odds: bucket_cell::faults::Odds,
    every: Duration,
) -> (Arc<ObjectBucket>, Arc<bucket_cell::faults::Gate>) {
    let (bucket, gate, _sched) = seeded_bucket_with_scheduler(objects, odds, every);
    (bucket, gate)
}

// ================================================================================================
// Helpers for standalone scenario suites (cold_base, gates, post_copy, read_only,
// reopen, sqlite, staging, wal) so `madsim/world.rs` can be deleted cleanly.
// ================================================================================================

/// What a standalone scenario host keeps beyond cells and control API.
#[derive(Clone, Copy, Debug)]
pub struct Kept {
    pub peers: Option<u8>,
    pub part_cache: bool,
    pub ephemeral: bool,
    pub more_shards: u8,
    pub cache_bytes: Option<u64>,
    pub extra_rw_disks: u8,
    pub alternating_zones: bool,
    pub nvme_part_cache: bool,
    pub ratchet: RatchetPolicy,
    /// Each host's peers are listed to it by their names, itself by its address.
    pub peers_by_name: bool,
}

impl Kept {
    pub const NONE: Self = Self {
        peers: None,
        part_cache: false,
        ephemeral: false,
        more_shards: 0,
        cache_bytes: None,
        extra_rw_disks: 0,
        alternating_zones: false,
        nvme_part_cache: false,
        ratchet: RatchetPolicy::Manual,
        peers_by_name: false,
    };

    pub const fn peer_wal(count: u8) -> Self {
        Self { peers: Some(count), ..Self::NONE }
    }

    pub const fn multi_disk(extra: u8) -> Self {
        Self { extra_rw_disks: extra, ..Self::NONE }
    }

    pub const fn with_alternating_zones(mut self) -> Self {
        self.alternating_zones = true;
        self
    }

    pub const fn with_peers_by_name(mut self) -> Self {
        self.peers_by_name = true;
        self
    }

    pub const fn with_ratchet(mut self, ratchet: RatchetPolicy) -> Self {
        self.ratchet = ratchet;
        self
    }

    pub const fn with_nvme_part_cache(mut self) -> Self {
        self.nvme_part_cache = true;
        self
    }

    pub const fn part_cache() -> Self {
        Self { part_cache: true, ..Self::NONE }
    }

    pub const fn peers(count: u8) -> Self {
        Self { peers: Some(count), part_cache: true, ..Self::NONE }
    }

    pub fn ephemeral(count: u8) -> Self {
        Self { peers: Some(count), part_cache: true, ephemeral: true, ..Self::NONE }
    }

    pub fn shards(&self, root: &Path) -> Vec<PathBuf> {
        if !self.part_cache && self.peers.is_none() && self.more_shards == 0 {
            return Vec::new();
        }
        std::iter::once(root.join("part-cache"))
            .chain((1..=self.more_shards).map(|s| root.join(format!("cache{s}/part-cache"))))
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Seat {
    pub ip: IpAddr,
    pub token: u64,
    pub peers: Option<Vec<IpAddr>>,
}

impl Seat {
    pub fn host(host: u8, kept: Kept) -> Self {
        let peers = kept.peers.map(|count| (1..=count).map(host_ip).collect());
        Self { ip: host_ip(host), token: u64::from(host), peers }
    }
}

#[derive(Clone)]
pub enum Home {
    Shared(Arc<ObjectBucket>),
    At {
        url: String,
        kms_url: Option<String>,
        allow_local: bool,
        peer_address: Option<String>,
        peers: Vec<String>,
        part_cache: bool,
    },
}

type NodeKey = (std::thread::ThreadId, madsim::task::NodeId);

fn scenario_daemons() -> &'static Mutex<HashMap<NodeKey, Arc<Daemon>>> {
    static DAEMONS: OnceLock<Mutex<HashMap<NodeKey, Arc<Daemon>>>> = OnceLock::new();
    DAEMONS.get_or_init(Default::default)
}

/// What the last boot that failed on each host said, until one of its boots succeeds: the next may
/// wait long before it says the same (`BUGGIFY`'s late start).
fn scenario_boot_failures() -> &'static Mutex<HashMap<NodeKey, String>> {
    static FAILURES: OnceLock<Mutex<HashMap<NodeKey, String>>> = OnceLock::new();
    FAILURES.get_or_init(Default::default)
}

/// What the last boot of `node`'s daemon said, if it failed and none succeeded since.
pub fn boot_failure(node: madsim::task::NodeId) -> Option<String> {
    let key = (std::thread::current().id(), node);
    scenario_boot_failures().lock().unwrap().get(&key).cloned()
}

fn scenario_fenced() -> &'static Mutex<Vec<NodeKey>> {
    static FENCED: OnceLock<Mutex<Vec<NodeKey>>> = OnceLock::new();
    FENCED.get_or_init(Default::default)
}

pub fn current_daemon() -> Option<Arc<Daemon>> {
    daemon_on(madsim::plugin::node())
}

pub fn daemon_on(node: madsim::task::NodeId) -> Option<Arc<Daemon>> {
    let key = (std::thread::current().id(), node);
    scenario_daemons().lock().unwrap().get(&key).cloned()
}

pub fn daemon_now(node: madsim::task::NodeId) -> Weak<Daemon> {
    daemon_on(node).map_or_else(Weak::new, |d| Arc::downgrade(&d))
}

pub fn started_again_since(node: madsim::task::NodeId, then: &Weak<Daemon>) -> bool {
    !matches!((then.upgrade(), daemon_on(node)), (Some(a), Some(b)) if Arc::ptr_eq(&a, &b))
}

pub fn forget_daemon(node: madsim::task::NodeId) {
    let key = (std::thread::current().id(), node);
    scenario_daemons().lock().unwrap().remove(&key);
}

fn is_fenced_scenario(node: madsim::task::NodeId) -> bool {
    let key = (std::thread::current().id(), node);
    scenario_fenced().lock().unwrap().contains(&key)
}

pub fn unfence_host(node: madsim::task::NodeId) {
    let key = (std::thread::current().id(), node);
    scenario_fenced().lock().unwrap().retain(|entry| *entry != key);
}

pub async fn kill_down(node: madsim::task::NodeId) {
    let crashed_host = node_local::node_id_u64(node);
    // Emit at the crash instant BEFORE `node_local::kill`'s 1s drain sleep so peer EOF
    // detection on surviving hosts is ordered after the crash (Specular trigger-point rule).
    bucket_cell::trace_peer_wal!(
        host: crashed_host,
        cell: None,
        bucket_cell::spec_trace::PeerWalEventKind::CrashHost { crashed_host }
    );
    while !node_local::kill(node).await {}
    forget_daemon(node);
}

pub async fn fence_host(node: madsim::task::NodeId) {
    let key = (std::thread::current().id(), node);
    {
        let mut g = scenario_fenced().lock().unwrap();
        if !g.contains(&key) {
            g.push(key);
        }
    }
    kill_down(node).await;
}

pub async fn restart_host(node: madsim::task::NodeId) {
    let crashed_host = node_local::node_id_u64(node);
    bucket_cell::trace_peer_wal!(
        host: crashed_host,
        cell: None,
        bucket_cell::spec_trace::PeerWalEventKind::CrashHost { crashed_host }
    );
    let _ = node_local::kill(node).await;
    forget_daemon(node);
    node_local::start(node);
}

pub async fn boot(host: u8, root: &Path, home: Home, kept: Kept) {
    boot_at(Seat::host(host, kept), root, home, kept).await;
}

pub async fn boot_at(seat: Seat, root: &Path, home: Home, kept: Kept) {
    let Seat { ip, token, peers } = seat;
    node_local::starting();
    if is_fenced_scenario(madsim::plugin::node()) {
        std::future::pending::<()>().await;
    }
    host_fs::may_block(|| {
        while let Err(err) = host_fs::create_dir_all_durably(root) {
            log::info!("madsim: making {}, as the seed failed it: {err}", root.display());
        }
    });
    let mut cfg = Config::default();
    cfg.daemon.vm_socket = Some(root.join("vms.sock"));
    cfg.daemon.token = Some(token);
    cfg.daemon.control_socket = Some(PathBuf::from(SocketAddr::new(ip, CONTROL).to_string()));
    cfg.daemon.tenants_dir = Some(root.join("tenants"));
    cfg.bucket.ratchet = kept.ratchet;
    cfg.memory.bytes = Some(ByteSize(256 << 20));
    if kept.extra_rw_disks > 0 {
        for idx in 0..=kept.extra_rw_disks {
            cfg.disks.push(DiskEntryConfig {
                id: Some(format!("disk-{idx}")),
                path: root.join(format!("disk{idx}")),
                cap: None,
                headroom: None,
                cache_cap: None,
                dirty_budget: None,
                placement: PlacementSpec::ReadWrite,
            });
        }
    } else {
        cfg.disks.push(DiskEntryConfig {
            id: Some("disk-0".to_owned()),
            path: root.to_path_buf(),
            cap: None,
            headroom: None,
            cache_cap: None,
            dirty_budget: None,
            placement: PlacementSpec::ReadWrite,
        });
        for shard in 1..=kept.more_shards {
            cfg.disks.push(DiskEntryConfig {
                id: Some(format!("disk-{shard}")),
                path: root.join(format!("cache{shard}")),
                cap: None,
                headroom: None,
                cache_cap: None,
                dirty_budget: None,
                placement: PlacementSpec::Drain,
            });
        }
    }
    cfg.disk.part_cache =
        kept.part_cache || kept.nvme_part_cache || kept.peers.is_some() || kept.more_shards > 0;
    if kept.nvme_part_cache {
        cfg.disk.part_cache_dirs = vec![root.join("nvme-part-cache")];
    }
    cfg.disk.cache_cap = kept.cache_bytes.map(ByteSize);
    if kept.ephemeral {
        cfg.disk.ephemeral_journal = Some(root.join("ephemeral"));
    }
    if let Some(peers) = peers {
        cfg.peers.address = Some(SocketAddr::new(ip, PEERS).to_string());
        let hosts = 1..=kept.peers.unwrap_or(0);
        let known_as = |to: IpAddr| match hosts.clone().find(|&host| host_ip(host) == to) {
            Some(host) if kept.peers_by_name && to != ip => peer_by_name(host),
            _ => SocketAddr::new(to, PEERS).to_string(),
        };
        cfg.peers.peers = peers.into_iter().map(known_as).collect();
        if kept.alternating_zones {
            let host_octet = match ip {
                IpAddr::V4(v4) => v4.octets()[3],
                IpAddr::V6(_) => 0,
            };
            cfg.peers.zone = Some(format!("zone-{}", host_octet % 2));
        }
        cfg.peers.tls_dir =
            Some(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/peer-tls")));
    }
    let (shared, env_vars) = match home {
        Home::Shared(bucket) => {
            cfg.bucket.url = Some("memory:///cells".to_owned());
            (Some(bucket), vec![("CLADEFS_MASTER_KEY", master_key())])
        }
        Home::At { url, kms_url, allow_local, peer_address, peers, part_cache } => {
            cfg.bucket.url = Some(url);
            cfg.kms.url = kms_url;
            cfg.kms.allow_local = Some(allow_local);
            if let Some(address) = peer_address {
                cfg.peers.address = Some(address);
                cfg.peers.peers = peers;
                cfg.peers.tls_dir =
                    Some(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/peer-tls")));
            }
            if part_cache {
                cfg.disk.part_cache = true;
            }
            (None, Vec::new())
        }
    };
    node_local::env::set_vars(env_vars);
    let daemon = Daemon::new();
    let key = (std::thread::current().id(), madsim::plugin::node());
    scenario_daemons().lock().unwrap().insert(key, daemon.clone());
    if let Some(bucket) = shared {
        daemon.use_bucket(bucket);
    }
    if let Err(err) = daemon.boot_embedded(cfg).await {
        log::error!("madsim: {BOOT_FAILED}: {err:#}");
        scenario_boot_failures().lock().unwrap().insert(key, format!("{err:#}"));
        node_local::exit_and_restart();
        std::future::pending::<()>().await;
    }
    scenario_boot_failures().lock().unwrap().remove(&key);
    let home = daemon.home_bucket().expect("a booted daemon's home bucket");
    check_booted_storage(ip, &home).await;
    std::future::pending::<()>().await;
}

pub fn hosts_keeping(
    count: u8,
    bucket: &Arc<ObjectBucket>,
    kept: Kept,
) -> (Vec<madsim::runtime::NodeHandle>, Vec<PathBuf>) {
    let roots: Vec<_> =
        (1..=count).map(|host| Path::new(ROOTS).join(format!("host{host}"))).collect();
    let nodes = (1..=count)
        .zip(&roots)
        .map(|(host, root)| {
            let (root, bucket) = (root.clone(), bucket.clone());
            node_local::build_node(
                |b| b.name(format!("host{host}")).ip(host_ip(host)),
                move || {
                    let (root, home) = (root.clone(), Home::Shared(bucket.clone()));
                    async move { boot(host, &root, home, kept).await }
                },
            )
        })
        .collect();
    (nodes, roots)
}

pub fn manager_node() -> madsim::runtime::NodeHandle {
    madsim::runtime::Handle::current().create_node().name("vm manager").ip(host_ip(100)).build()
}

pub async fn connect(host: u8) -> CladefsdClient<tonic::transport::Channel> {
    connect_with(host, STARTED_WITHIN, Duration::from_millis(100), "").await
}

pub async fn connect_with(
    host: u8,
    timeout: Duration,
    poll: Duration,
    prefix: &str,
) -> CladefsdClient<tonic::transport::Channel> {
    let mut failed = None;
    for _ in 0..(timeout.as_millis() / poll.as_millis()).max(1) {
        match cladefs::cladefsd::control::connect(control(host)).await {
            Ok(client) => return client,
            Err(err) => failed = Some(err),
        }
        madsim::time::sleep(poll).await;
    }
    panic!("{prefix}host {host}'s control API never answered: {failed:?}");
}

pub fn world() -> (Arc<ObjectBucket>, Arc<bucket_cell::faults::Gate>) {
    let (bucket, gate, _) = world_of_objects();
    (bucket, gate)
}

pub fn world_of_objects()
-> (Arc<ObjectBucket>, Arc<bucket_cell::faults::Gate>, Arc<object_store::memory::InMemory>) {
    world_spaced(Duration::ZERO)
}

pub fn world_spaced(
    every: Duration,
) -> (Arc<ObjectBucket>, Arc<bucket_cell::faults::Gate>, Arc<object_store::memory::InMemory>) {
    let _ = cladefs::cladefsd::logging::to_stderr();
    bucket_cell::buggify::enable(madsim::runtime::Handle::current().seed());
    drop(bucket_cell::buggify::violations());
    let objects = Arc::new(object_store::memory::InMemory::new());
    let (bucket, seeded) = seeded_bucket(objects.clone(), ODDS, every);
    (bucket, seeded, objects)
}
