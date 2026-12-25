// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Boots on a bucket of each storage version, under madsim (doc-28; board 17383, review 1153).

use super::*;
use bucket_cell::faults::{Odds, Seeded, SeededBackend};
use bucket_cell::identity::{self, Details};
use bucket_cell::layout;
use bucket_cell::metadata::Metadata;
use cladefs_core::config::RatchetPolicy;
use formats::gates::CURRENT_STORAGE;
use madsim::runtime::NodeHandle;
use std::collections::BTreeSet;
use std::sync::Mutex;

const URL: &str = "memory:///home";
const HOSTS: u8 = 2;

/// Host-disk scratch directory for a simulation's `LocalKms` trees (board 14617).
///
/// Allocates the lowest unused in-process slot under `std::env::temp_dir()` via atomic `mkdir`
/// alone so `MADSIM_TEST_CHECK_DETERMINISM=1` never diverges on `tempfile`'s RNG draws.
struct KmsDirs {
    path: PathBuf,
    slot: usize,
}

impl KmsDirs {
    fn active() -> &'static Mutex<BTreeSet<usize>> {
        // Process-wide registry of live host-disk KMS scratch slots across simulations in this
        // process (outside the simulation).
        static ACTIVE: std::sync::OnceLock<Mutex<BTreeSet<usize>>> = std::sync::OnceLock::new();
        ACTIVE.get_or_init(Default::default)
    }

    fn create() -> Self {
        let slot = {
            let mut active = Self::active().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let slot = (0usize..).find(|slot| !active.contains(slot)).unwrap();
            active.insert(slot);
            slot
        };
        let pid = std::process::id();
        let base = std::env::temp_dir();
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        for attempt in 0u64.. {
            let path = base.join(format!("cladefs-madsim-kms-{pid}-{slot}-{attempt}"));
            match builder.create(&path) {
                Ok(()) => return Self { path, slot },
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    Self::active()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&slot);
                    panic!("creating KMS directory {}: {err}", path.display());
                }
            }
        }
        unreachable!()
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for KmsDirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
        Self::active().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.slot);
    }
}

struct GateSetup {
    metadata: Option<Vec<u8>>,
    kept: Kept,
    foreign_kms: bool,
}

struct GateWorld {
    seen: Arc<ObjectBucket>,
    faults: Arc<Seeded>,
    nodes: Vec<NodeHandle>,
    _kmses: KmsDirs,
}

impl GateWorld {
    async fn boot(odds: Odds, setup: GateSetup) -> Self {
        let _ = cladefs::cladefsd::logging::to_stderr();
        bucket_cell::buggify::enable(madsim::runtime::Handle::current().seed());
        let kms_dirs = KmsDirs::create();
        let objects = Arc::new(object_store::memory::InMemory::new());
        let seen = Arc::new(ObjectBucket::new(objects.clone(), "home"));
        let faults = Arc::new(Seeded::new(objects, madsim::rand::random(), Odds::NONE));
        madsim::task::spawn(faults.clone().schedule(SCHEDULED_EVERY));
        bucket_cell::clouds::serve(URL, Arc::new(SeededBackend(faults.clone())));

        let dir1 = kms_dirs.path().join("kms1");
        extent_keys::kms::LocalKms::open(&dir1).unwrap().create(0).unwrap();
        let kms1 = format!("local://{}", dir1.display());

        let dir2 = kms_dirs.path().join("kms2");
        extent_keys::kms::LocalKms::open(&dir2).unwrap().create(0).unwrap();
        let kms2 = format!("local://{}", dir2.display());

        let details = Details {
            provider: Some("memory".to_owned()),
            region: Some("region-1".to_owned()),
            url: Some(URL.to_owned()),
            kms: Some(kms1.clone()),
            ..Details::default()
        };
        let opened = ObjectBucket::from_url(URL).unwrap();
        identity::format(&opened, &details).await.unwrap();

        bucket_cell::Bucket::delete(&opened, layout::METADATA).await.unwrap();
        if let Some(bytes) = setup.metadata {
            let made = bucket_cell::bucket::create(&opened, layout::METADATA, bytes);
            assert!(matches!(made.await.unwrap(), bucket_cell::bucket::Created::Created(_)));
        }

        faults.set(odds);
        let host_kms = if setup.foreign_kms { kms2 } else { kms1 };
        let peers: Vec<String> = (1..=HOSTS).map(|host| peer(host).to_string()).collect();
        let nodes = (1..=HOSTS)
            .map(|host| {
                let root = Path::new(ROOTS).join(format!("host{host}"));
                let home = Home::At {
                    url: URL.to_owned(),
                    kms_url: Some(host_kms.clone()),
                    allow_local: true,
                    peer_address: Some(peer(host).to_string()),
                    peers: peers.clone(),
                    part_cache: true,
                };
                let kept = setup.kept;
                node_local::build_node(
                    |b| b.name(format!("host{host}")).ip(control(host).ip()),
                    move || {
                        let (root, home) = (root.clone(), home.clone());
                        async move { boot(host, &root, home, kept).await }
                    },
                )
            })
            .collect();
        Self { seen, faults, nodes, _kmses: kms_dirs }
    }

    fn node(&self, host: u8) -> NodeHandle {
        let id = self.nodes[usize::from(host) - 1].id();
        madsim::runtime::Handle::current().get_node(id).unwrap()
    }
}

/// How long hosts are given to boot, whatever their bucket's faults.
const BOOTED_WITHIN: Duration = Duration::from_secs(120);

/// The storage version of the bucket an older build left: one this build doesn't write.
const OLDER: u32 = formats::gates::OLDEST_WRITABLE_STORAGE - 1;

impl GateWorld {
    fn serving(&self, host: u8) -> bool {
        daemon_on(self.node(host).id()).is_some_and(|daemon| daemon.serving())
    }

    /// Waits until each host serves and writes the storage version `storage`.
    async fn all_write(&self, storage: u32) {
        madsim::time::timeout(BOOTED_WITHIN, async {
            for host in 1..=HOSTS {
                loop {
                    let writes = daemon_on(self.node(host).id())
                        .filter(|daemon| daemon.serving())
                        .map(|daemon| daemon.host().bucket_host().ratchet().storage());
                    if writes == Some(storage) {
                        break;
                    }
                    madsim::time::sleep(Duration::from_millis(100)).await;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("hosts never served at storage {storage}"));
    }

    /// Checks that no host serves for a while, each refusing its boot, nor writes over
    /// `metadata.json`, still `left`.
    async fn none_boots(&self, left: &[u8]) {
        madsim::time::sleep(Duration::from_secs(60)).await;
        for host in 1..=HOSTS {
            assert!(!self.serving(host), "host {host} booted");
        }
        let stored = bucket_cell::Bucket::get(&*self.seen, layout::METADATA).await.unwrap();
        assert_eq!(&stored.bytes[..], left, "its `metadata.json` was written");
    }

    async fn metadata(&self) -> Metadata {
        bucket_cell::gates::metadata(&*self.seen).await.unwrap().unwrap()
    }
}

/// `[bucket] ratchet = "latest"`: hosts boot on a bucket an older build left, under
/// faults and, in half the seeds, beside an operator's own ratchet of it, and raise it to this
/// build's storage version, saying still that it may hold the older one's objects.
#[madsim::test]
async fn hosts_raise_an_older_builds_bucket_to_their_storage_version() {
    use madsim::rand::Rng as _;
    let setup = GateSetup {
        metadata: Some(metadata_at(OLDER)),
        kept: Kept::NONE.with_ratchet(RatchetPolicy::Latest),
        foreign_kms: false,
    };
    let world = GateWorld::boot(ODDS, setup).await;
    let seen = world.seen.clone();
    // Not always: an operator there raises it for hosts that can't.
    let after = Duration::from_millis(madsim::rand::thread_rng().gen_range(0..2000));
    let operator = madsim::rand::thread_rng().gen_bool(0.5).then(|| {
        madsim::task::spawn(async move {
            madsim::time::sleep(after).await;
            bucket_cell::gates::ratchet(&*seen, CURRENT_STORAGE).await.unwrap();
        })
    });
    world.all_write(CURRENT_STORAGE).await;
    if let Some(operator) = operator {
        operator.await.unwrap();
    }
    world.faults.set(Odds::NONE);
    let metadata = world.metadata().await;
    assert_eq!(metadata.storage, CURRENT_STORAGE);
    assert_eq!(metadata.storage_versions, BTreeSet::from([OLDER, CURRENT_STORAGE]));
}

/// `[bucket] ratchet = "manual"`, the default: hosts refuse to boot on a bucket at a storage version they don't
/// write, leaving it as it was, and boot with no restart of theirs once an operator ratchets it.
#[madsim::test]
async fn hosts_leaving_the_ratchet_to_an_operator_boot_once_they_did() {
    let left = metadata_at(OLDER);
    let setup = GateSetup {
        metadata: Some(left.clone()),
        kept: Kept::NONE.with_ratchet(RatchetPolicy::Manual),
        foreign_kms: false,
    };
    let world = GateWorld::boot(Odds::NONE, setup).await;
    world.none_boots(&left).await;
    bucket_cell::gates::ratchet(&*world.seen, CURRENT_STORAGE).await.unwrap();
    world.all_write(CURRENT_STORAGE).await;
}

/// Review 1153: a boot refused for a foreign KMS leaves its bucket's metadata as it was, one that
/// ratchets among them.
#[madsim::test]
async fn a_boot_refused_leaves_its_buckets_metadata_as_it_was() {
    let left = metadata_at(OLDER);
    let setup = GateSetup {
        metadata: Some(left.clone()),
        kept: Kept::NONE.with_ratchet(RatchetPolicy::Latest),
        foreign_kms: true,
    };
    GateWorld::boot(Odds::NONE, setup).await.none_boots(&left).await;
}

/// A bucket a newer build ratcheted past what this one reads is refused, whatever the policy.
#[madsim::test]
async fn a_newer_builds_bucket_refuses_boot() {
    let left = metadata_at(CURRENT_STORAGE + 1);
    let setup = GateSetup { metadata: Some(left.clone()), kept: Kept::NONE, foreign_kms: false };
    GateWorld::boot(Odds::NONE, setup).await.none_boots(&left).await;
}

/// So is one whose `metadata.json` is of a format this build doesn't read.
#[madsim::test]
async fn metadata_of_an_unread_format_refuses_boot() {
    let mut metadata = Metadata::at(CURRENT_STORAGE);
    metadata.format = bucket_cell::metadata::FORMAT.current + 1;
    let left = metadata.encode().unwrap();
    let setup = GateSetup { metadata: Some(left.clone()), kept: Kept::NONE, foreign_kms: false };
    GateWorld::boot(Odds::NONE, setup).await.none_boots(&left).await;
}
