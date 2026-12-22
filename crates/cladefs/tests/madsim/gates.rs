// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single-bucket metadata boot tests under madsim (boards 17383, review 1153).

use super::*;
use bucket_cell::faults::{Odds, Seeded, SeededBackend};
use bucket_cell::identity::{self, Details};
use bucket_cell::layout;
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

/// A bucket formatted by an older build (`storage_versions: [STORAGE - 1]`) boots cleanly under
/// faults, warns of the unread version, and appends this build's `formats::STORAGE` without
/// dropping the earlier version.
#[madsim::test]
async fn older_storage_version_bucket_boots_under_faults_and_records_current() {
    use bucket_cell::metadata::{FORMAT, Metadata};
    let older = formats::STORAGE - 1;
    let initial = Metadata { format: FORMAT.version, storage_versions: BTreeSet::from([older]) };
    let world = GateWorld::boot(
        ODDS,
        GateSetup { metadata: Some(initial.encode()), kept: Kept::NONE, foreign_kms: false },
    )
    .await;
    world.faults.set(Odds::NONE);
    madsim::time::timeout(Duration::from_secs(120), async {
        for host in 1..=HOSTS {
            while !daemon_on(world.node(host).id()).is_some_and(|daemon| daemon.serving()) {
                madsim::time::sleep(Duration::from_millis(100)).await;
            }
        }
    })
    .await
    .expect("hosts never booted against older-storage bucket");
    let stored = bucket_cell::Bucket::get(&*world.seen, layout::METADATA).await.unwrap();
    let metadata = Metadata::decode(&stored.bytes).unwrap();
    assert_eq!(metadata.storage_versions, BTreeSet::from([older, formats::STORAGE]));
}

/// Review 1153: a boot refused for a foreign KMS leaves `metadata.json` untouched.
#[madsim::test]
async fn a_boot_refused_by_foreign_kms_leaves_metadata_untouched() {
    use bucket_cell::metadata::{FORMAT, Metadata};
    let older = formats::STORAGE - 1;
    let initial = Metadata { format: FORMAT.version, storage_versions: BTreeSet::from([older]) };
    let initial_bytes = initial.encode();
    let world = GateWorld::boot(
        Odds::NONE,
        GateSetup { metadata: Some(initial_bytes.clone()), kept: Kept::NONE, foreign_kms: true },
    )
    .await;
    madsim::time::sleep(Duration::from_secs(60)).await;
    let stored = bucket_cell::Bucket::get(&*world.seen, layout::METADATA).await.unwrap();
    assert_eq!(stored.bytes.as_ref(), initial_bytes.as_slice(), "its `metadata.json` was written");
    for host in 1..=HOSTS {
        let serving = daemon_on(world.node(host).id()).is_some_and(|daemon| daemon.serving());
        assert!(!serving, "host {host} booted under a KMS its bucket doesn't record");
    }
}

/// A bucket whose `metadata.json` carries an unsupported metadata format version is refused at
/// daemon boot.
#[madsim::test]
async fn corrupt_metadata_format_refuses_boot() {
    let bad_format = bucket_cell::metadata::FORMAT.version + 1;
    let bad = format!(r#"{{"format":{bad_format},"storage_versions":[{}]}}"#, formats::STORAGE)
        .into_bytes();
    let world = GateWorld::boot(
        Odds::NONE,
        GateSetup { metadata: Some(bad), kept: Kept::NONE, foreign_kms: false },
    )
    .await;
    madsim::time::sleep(Duration::from_secs(30)).await;
    for host in 1..=HOSTS {
        let serving = daemon_on(world.node(host).id()).is_some_and(|daemon| daemon.serving());
        assert!(!serving, "host {host} booted on unsupported metadata format");
    }
}
