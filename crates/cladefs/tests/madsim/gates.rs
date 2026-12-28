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
pub(super) struct KmsDirs {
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

    pub(super) fn create() -> Self {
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

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for KmsDirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
        Self::active().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.slot);
    }
}

/// What the hosts find in their bucket.
enum Leaves {
    /// This build's objects, and this `metadata.json`.
    Metadata(Vec<u8>),
    /// All of the build's before.
    Older,
}

struct GateSetup {
    left: Leaves,
    kept: Kept,
    foreign_kms: bool,
}

struct GateWorld {
    seen: Arc<ObjectBucket>,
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

        match setup.left {
            Leaves::Metadata(bytes) => {
                bucket_cell::Bucket::delete(&opened, layout::METADATA).await.unwrap();
                let made = bucket_cell::bucket::create(&opened, layout::METADATA, bytes);
                assert!(matches!(made.await.unwrap(), bucket_cell::bucket::Created::Created(_)));
            }
            Leaves::Older => {
                let kms = Arc::new(extent_keys::kms::LocalKms::open(&dir1).unwrap());
                let kms = bucket_cell::keys::CachingKms::new(kms);
                bucket_cell::upgrade::testing::turn_back(&opened, &kms).await;
            }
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
        Self { seen, nodes, _kmses: kms_dirs }
    }

    fn node(&self, host: u8) -> NodeHandle {
        let id = self.nodes[usize::from(host) - 1].id();
        madsim::runtime::Handle::current().get_node(id).unwrap()
    }
}

/// How long hosts are given to boot, whatever their bucket's faults.
const BOOTED_WITHIN: Duration = Duration::from_secs(120);

/// The storage version of the bucket the build before left, which this one only converts.
const OLDER: u32 = formats::gates::CONVERTED_STORAGE;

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
    /// `metadata.json`, still `left`; and returns what each says of it.
    async fn none_boots(&self, left: &[u8]) -> Vec<String> {
        madsim::time::sleep(Duration::from_secs(60)).await;
        for host in 1..=HOSTS {
            assert!(!self.serving(host), "host {host} booted");
        }
        let stored = bucket_cell::Bucket::get(&*self.seen, layout::METADATA).await.unwrap();
        assert_eq!(&stored.bytes[..], left, "its `metadata.json` was written");
        let said = |host| sim::cluster::boot_failure(self.node(host).id());
        (1..=HOSTS).map(|host| said(host).expect("a boot that failed says why")).collect()
    }

    async fn metadata(&self) -> Metadata {
        bucket_cell::gates::metadata(&*self.seen).await.unwrap().unwrap()
    }
}

/// Hosts refuse to boot on a bucket of the build before, whatever `[bucket] ratchet` says, leaving
/// it as it was and saying what converts it, and boot with no restart of theirs once an operator
/// did.
async fn hosts_boot_once_their_bucket_is_converted(policy: RatchetPolicy) {
    let kept = Kept::NONE.with_ratchet(policy);
    let setup = GateSetup { left: Leaves::Older, kept, foreign_kms: false };
    let world = GateWorld::boot(Odds::NONE, setup).await;
    for said in world.none_boots(&metadata_at(OLDER)).await {
        assert!(said.contains("cladefsctl sweep-storage"), "{said}");
    }
    let ratcheted = bucket_cell::gates::ratchet(&*world.seen, CURRENT_STORAGE).await;
    assert!(ratcheted.is_err(), "ratcheted with none of it converted: {ratcheted:?}");
    let kms = async |_| panic!("it has no cell yet, whose keys it would need");
    let options = bucket_cell::upgrade::Options::default();
    let report = bucket_cell::upgrade::convert(&*world.seen, kms, options).await.unwrap();
    assert!(report.done, "{report:?}");
    world.all_write(CURRENT_STORAGE).await;
    let metadata = world.metadata().await;
    assert_eq!(metadata.storage_versions, BTreeSet::from([CURRENT_STORAGE]));
}

#[madsim::test]
async fn hosts_that_ratchet_boot_once_their_bucket_is_converted() {
    hosts_boot_once_their_bucket_is_converted(RatchetPolicy::Latest).await;
}

#[madsim::test]
async fn hosts_that_leave_the_ratchet_boot_once_their_bucket_is_converted() {
    hosts_boot_once_their_bucket_is_converted(RatchetPolicy::Manual).await;
}

/// Review 1153: a boot refused for a foreign KMS leaves its bucket's metadata as it was, one that
/// ratchets among them.
#[madsim::test]
async fn a_boot_refused_leaves_its_buckets_metadata_as_it_was() {
    let left = metadata_at(OLDER);
    let setup = GateSetup {
        left: Leaves::Metadata(left.clone()),
        kept: Kept::NONE.with_ratchet(RatchetPolicy::Latest),
        foreign_kms: true,
    };
    GateWorld::boot(Odds::NONE, setup).await.none_boots(&left).await;
}

/// A bucket a newer build ratcheted past what this one reads is refused, whatever the policy.
#[madsim::test]
async fn a_newer_builds_bucket_refuses_boot() {
    let left = metadata_at(CURRENT_STORAGE + 1);
    let setup =
        GateSetup { left: Leaves::Metadata(left.clone()), kept: Kept::NONE, foreign_kms: false };
    GateWorld::boot(Odds::NONE, setup).await.none_boots(&left).await;
}

/// So is one whose `metadata.json` is of a format this build doesn't read.
#[madsim::test]
async fn metadata_of_an_unread_format_refuses_boot() {
    let mut metadata = Metadata::at(CURRENT_STORAGE);
    metadata.format = bucket_cell::metadata::FORMAT.current + 1;
    let left = metadata.encode().unwrap();
    let setup =
        GateSetup { left: Leaves::Metadata(left.clone()), kept: Kept::NONE, foreign_kms: false };
    GateWorld::boot(Odds::NONE, setup).await.none_boots(&left).await;
}

/// A boot whose bucket is out of reach tries for as long as one read of it may take (30 s here), and
/// fails: not again for each thing it might read next, its host's supervisor none the wiser.
#[madsim::test]
async fn a_boot_out_of_reach_of_its_bucket_gives_up_once() {
    let setup = GateSetup {
        left: Leaves::Metadata(metadata_at(CURRENT_STORAGE)),
        kept: Kept::NONE,
        foreign_kms: false,
    };
    let world = GateWorld::boot(Odds { fail_before: 1.0, ..Odds::NONE }, setup).await;
    madsim::time::sleep(Duration::from_secs(45)).await;
    for host in 1..=HOSTS {
        let said = sim::cluster::boot_failure(world.node(host).id());
        let said = said.unwrap_or_else(|| panic!("host {host} tries still"));
        assert!(said.contains("reading home bucket"), "{said}");
    }
}
