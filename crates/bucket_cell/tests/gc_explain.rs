// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Board 17055. Compare read-only observations with the writer and the real collector.
#![cfg(not(madsim))]

use bucket_cell::collector::{
    Collector,
    explain::{Explanation, Fate, Source},
};
use bucket_cell::evidence::{self, Of, Unit};
use bucket_cell::layout::{CellId, NewVersion, Origin, test_cell};
use bucket_cell::testing::{self, Direct, Fault, SimBucket, VERSION};
use bucket_cell::{Bucket, Commit, Error, SegmentBuilder, Writer, layout, lifecycle, reader_pin};
use extent_device::ExtentId;
use futures::executor::block_on;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

async fn commit(writer: &Writer<Direct>, commit: Commit, versions: &[u64]) -> u64 {
    let cuts = versions.iter().map(|&id| NewVersion { id, keep_last: None }).collect();
    let closed = SegmentBuilder::from(commit).close_with_versions(&mut writer.chain(), cuts);
    let segment = writer.add_segment(closed.frame(writer.keys().encrypting())).unwrap();
    writer.upload(segment).await.unwrap();
    writer.acknowledge().await.unwrap();
    writer.state_now().await.unwrap();
    segment
}

// Two compressible segments and a standalone extent. The head keeps one extent of the first
// segment. An exact checkpoint at the cut and one at the head separate data from replay needs.
async fn image(bucket: &Arc<Direct>, cell: CellId, names: &[u64]) -> (Writer<Direct>, Origin) {
    lifecycle::create(&**bucket, cell, 0).await.unwrap();
    let writer = Writer::open(bucket.clone(), cell, 10, 1).await.unwrap();
    let first = writer.chain().next_sequence();
    let extent = |i| ExtentId::new(cell.id, first + i);
    commit(
        &writer,
        Commit {
            tag: 1,
            capacity: Some(1 << 40),
            extents: vec![(extent(0), vec![1; 4096]), (extent(1), vec![2; 8192])],
            ..Commit::default()
        },
        &[],
    )
    .await;
    let at = commit(
        &writer,
        Commit {
            tag: 2,
            extents: vec![(extent(2), vec![3; 16384])],
            own: vec![(first + 3, vec![4; 32768])],
            ..Commit::default()
        },
        names,
    )
    .await;
    writer.checkpoint().await.unwrap();
    commit(
        &writer,
        Commit { tag: 3, frees: vec![extent(1), extent(2), extent(3)], ..Commit::default() },
        &[],
    )
    .await;
    writer.checkpoint().await.unwrap();
    writer.state_now().await.unwrap();
    let origin = Origin { parent: cell, at, epoch: writer.epoch() };
    (writer, origin)
}

// Every retaining path must lead to a state the operator can find in the report.
fn assert_sources_resolve(report: &Explanation) {
    let sources: BTreeSet<_> = report.states.iter().map(|s| s.source).collect();
    for object in &report.objects {
        let paths = &object.paths;
        for source in paths.data.iter().chain(&paths.recovery).chain(&paths.evidence_for) {
            assert!(sources.contains(source), "missing {source:?} for {object:?}");
        }
    }
}

// Compare keys and stored sizes, including any pre-existing garbage and state turnover.
// A missing candidate, a spurious one or double counting any shared object fails this check.
async fn compare(bucket: &Direct, writer: &Writer<Direct>, id: u64) -> Explanation {
    let cell = writer.cell();
    let gc = Collector::new();
    let before = bucket.list("").await.unwrap();
    let head = bucket_cell::states::trusted(bucket, cell).await.unwrap();
    let report = gc.explain_cell(bucket, cell, Some(id)).await.unwrap();
    assert_sources_resolve(&report);
    assert_eq!(bucket.list("").await.unwrap(), before);
    assert_eq!(bucket_cell::states::trusted(bucket, cell).await.unwrap(), head);
    let existing = gc.dry_run_cell(bucket, cell).await.unwrap().doomed;
    let mut expected: BTreeMap<_, _> = existing.into_iter().map(|m| (m.key, m.size)).collect();
    for obj in report.objects.iter().filter(|o| o.fate == Fate::ReplacedState) {
        assert!(expected.insert(obj.key.clone().unwrap(), obj.bytes).is_none());
    }
    let baseline = expected.values().sum::<u64>();
    for obj in report.objects.iter().filter(|o| o.fate == Fate::Reclaimable) {
        assert!(expected.insert(obj.key.clone().unwrap(), obj.bytes).is_none());
    }
    writer.drop_versions(&BTreeSet::from([id])).await.unwrap();
    let before_sweep = bucket.list(&cell.prefix()).await.unwrap();
    let swept = gc.collect_cell(bucket, cell, id + 100).await.unwrap();
    let after = bucket.list(&cell.prefix()).await.unwrap();
    let actual: BTreeMap<_, _> = before_sweep
        .into_iter()
        .filter(|m| !after.iter().any(|a| a.key == m.key))
        .map(|m| (m.key, m.size))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(swept.deleted_bytes, baseline + report.drop.as_ref().unwrap().reclaimable_bytes);
    report
}

#[test]
fn sparse_version_drop_matches_whole_objects_after_last_name() {
    block_on(async {
        let bucket = Arc::new(Direct(SimBucket::new()));
        let (writer, origin) = image(&bucket, test_cell(1), &[VERSION, 11]).await;
        let extent = *writer.state().extents.keys().next().unwrap();
        evidence::write(
            &*bucket,
            Of { origin, tenant: writer.cell().tenant },
            &[Unit { extent, mib: 0, first: 1 }],
            testing::encrypting(writer.cell()),
        )
        .await
        .unwrap();
        let first = compare(&bucket, &writer, VERSION).await;
        let estimate = first.drop.unwrap();
        assert_eq!(estimate.logical_bytes, 61440);
        assert_eq!(estimate.reclaimable_bytes, 0);
        assert_eq!(estimate.compaction_logical_bytes, 0);
        let state = first.states.iter().find(|s| s.source == Source::Origin(origin.at)).unwrap();
        assert_eq!(state.capacity_bytes, Some(1 << 40));
        assert_eq!(state.versions, ["a", "b"]);
        let last = compare(&bucket, &writer, 11).await;
        let estimate = last.drop.unwrap();
        assert_eq!(estimate.compaction_logical_bytes, 8192);
        let partial = last.objects.iter().find(|o| o.paths.data.len() == 2).unwrap();
        assert_eq!(estimate.shared_physical_bytes, partial.bytes);
        assert!(partial.paths.data.contains(&Source::Head));
        let mut kinds: Vec<_> =
            last.objects.iter().filter(|o| o.fate == Fate::Reclaimable).map(|o| o.kind).collect();
        kinds.sort();
        assert_eq!(kinds, ["checkpoint", "evidence", "extent", "segment"]);
    });
}

#[test]
fn versions_at_different_segments_share_replay_until_the_last_drop() {
    block_on(async {
        let bucket = Arc::new(Direct(SimBucket::new()));
        let (writer, origin) = image(&bucket, test_cell(1), &[VERSION]).await;
        // The first origin has its own checkpoint. Two later origins replay from a newer one.
        let first = commit(&writer, Commit { tag: 4, ..Commit::default() }, &[12]).await;
        let second = commit(&writer, Commit { tag: 5, ..Commit::default() }, &[13]).await;
        commit(&writer, Commit { tag: 6, ..Commit::default() }, &[]).await;
        writer.checkpoint().await.unwrap();
        let report = compare(&bucket, &writer, 12).await;
        assert!(report.states.iter().any(|s| s.source == Source::Origin(origin.at)));
        assert!(report.objects.iter().any(|o| o.kind == "segment"
            && o.paths.recovery
                == BTreeSet::from([Source::Origin(first), Source::Origin(second)])));
        assert_eq!(report.drop.unwrap().reclaimable_bytes, 0);
        assert!(compare(&bucket, &writer, 13).await.drop.unwrap().reclaimable_bytes > 0);
        assert!(compare(&bucket, &writer, VERSION).await.drop.unwrap().reclaimable_bytes > 0);
    });
}

#[test]
fn replay_keeps_dead_data_until_the_next_checkpoint() {
    block_on(async {
        let bucket = Arc::new(Direct(SimBucket::new()));
        let cell = test_cell(1);
        let id = ExtentId::new(cell.id, 1);
        let (writer, origin) = testing::versioned(&bucket, cell, vec![(id, vec![5; 4096])]).await;
        commit(&writer, Commit { tag: 11, frees: vec![id], ..Commit::default() }, &[]).await;
        let report = compare(&bucket, &writer, VERSION).await;
        let data = report
            .objects
            .iter()
            .find(|o| o.paths.data.contains(&Source::Origin(origin.at)))
            .unwrap();
        assert!(data.paths.recovery.contains(&Source::Head));
        let estimate = report.drop.unwrap();
        assert!(!estimate.origin_kept);
        assert_eq!(estimate.reclaimable_bytes, 0);
        assert_eq!(estimate.shared_physical_bytes, 0);
        assert_eq!(estimate.recovery_only_logical_bytes, 4096);
        assert_eq!(estimate.recovery_only_physical_bytes, data.bytes);
        writer.checkpoint().await.unwrap();
        writer.state_now().await.unwrap();
        Collector::new().collect_cell(&*bucket, cell, 111).await.unwrap();
        assert!(!bucket.0.keys().contains(data.key.as_ref().unwrap()));
    });
}

#[test]
fn nested_and_cross_tenant_forks_keep_the_origin_without_disclosing_the_other_tenant() {
    block_on(async {
        let bucket = Arc::new(Direct(SimBucket::new()));
        let (cell, child, grandchild) = (test_cell(1), test_cell(2), test_cell(3));
        let (writer, origin) = image(&bucket, cell, &[VERSION]).await;
        testing::fork_version(&*bucket, child, VERSION, origin, 17).await.unwrap();
        let child_writer = Writer::open(bucket.clone(), child, 22, 2).await.unwrap();
        let at = testing::versioned_by(&child_writer, Vec::new(), 12).await;
        child_writer.state_now().await.unwrap();
        let from = Origin { parent: child, at, epoch: child_writer.epoch() };
        testing::fork_version(&*bucket, grandchild, 12, from, 23).await.unwrap();
        let inherited = Collector::new().explain_cell(&*bucket, child, Some(12)).await.unwrap();
        assert_eq!(inherited.parent, Some(cell.to_string()));
        assert_eq!(inherited.parent_at, Some(origin.at));
        assert!(inherited.states.iter().all(|s| s.inherited_logical_bytes == 61440));
        assert!(inherited.drop.unwrap().origin_kept);
        lifecycle::delete(&*bucket, child, 25, 3).await.unwrap();
        let deleted = Collector::new().explain_cell(&*bucket, child, None).await.unwrap();
        assert_sources_resolve(&deleted);
        assert_eq!(deleted.states.len(), 1);
        assert_eq!(deleted.states[0].source, Source::Origin(at));
        let private = CellId { tenant: 987654, id: 124578 };
        writer.share_version(VERSION, true).await.unwrap();
        testing::fork_version(&*bucket, private, VERSION, origin, 29).await.unwrap();
        // Relisting an expired reader at a still-referenced origin inhibits pass caching.
        // It must not hide the surviving forks or count the reader as a live hold.
        reader_pin::ReaderPin::acquire(&*bucket, cell, origin.at).await.unwrap();
        bucket.0.advance(reader_pin::PIN_STALE + 1);
        let (report, requests) =
            bucket.0.served(Collector::new().explain_cell(&*bucket.0, cell, None));
        let report = report.unwrap();
        assert!(requests.iter().all(|r| !r.contains(&private.prefix())
            && !r.starts_with("put ")
            && !r.starts_with("delete ")));
        assert!(report.references.iter().any(|r| r.status == "expired"));
        let text = serde_json::to_string(&report).unwrap();
        assert!(!text.contains(&private.to_string()));
        assert!(report.references.iter().any(|r| r.child.as_deref() == Some("other tenant")));
        assert!(
            report
                .references
                .iter()
                .any(|r| r.parent == child.to_string() && r.child == Some(grandchild.to_string()))
        );
        let report = compare(&bucket, &writer, VERSION).await;
        assert_eq!(report.drop.unwrap().reclaimable_bytes, 0);
    });
}

#[test]
fn an_expired_pin_goes_a_pass_before_what_it_kept() {
    block_on(async {
        for expired in [false, true] {
            let sim = SimBucket::new();
            let bucket = Arc::new(Direct(sim.clone()));
            let (writer, origin) = image(&bucket, test_cell(1), &[VERSION]).await;
            let pin =
                reader_pin::ReaderPin::acquire(&*bucket, writer.cell(), origin.at).await.unwrap();
            sim.advance(reader_pin::PIN_STALE + u64::from(expired));
            // Pass 1 reaps an expired reader pin while preserving the origin (passPrefixes,
            // board 18881); pass 2 then reclaims the origin's bytes once `<C>refs/<at>/` is empty.
            let report = compare(&bucket, &writer, VERSION).await;
            assert_eq!(report.drop.unwrap().reclaimable_bytes, 0);
            assert_eq!(report.references.iter().any(|r| r.status == "expired"), expired);
            assert_eq!(!sim.keys().contains(&pin.key().to_owned()), expired);
            let next =
                bucket_cell::collector::collect_cell(&*bucket, writer.cell(), 82).await.unwrap();
            assert_eq!(next.deleted_bytes > 0, expired);
        }
    });
}

#[test]
fn pin_appearing_after_survey_invalidates_estimate() {
    let sim = SimBucket::new();
    let bucket = Arc::new(Direct(sim.clone()));
    let (writer, origin) = block_on(image(&bucket, test_cell(1), &[VERSION]));
    let gc = Collector::new();
    let mut running = std::pin::pin!(gc.explain_cell(&*sim, writer.cell(), Some(VERSION)));
    let mut context = std::task::Context::from_waker(futures::task::noop_waker_ref());
    let mut inserted = false;
    let result = loop {
        if let std::task::Poll::Ready(done) = running.as_mut().poll(&mut context) {
            break done;
        }
        let request = sim.describe(0);
        sim.complete(0, Fault::None);
        if request == format!("list {}", layout::references(writer.cell())) {
            block_on(reader_pin::ReaderPin::acquire(&*bucket, writer.cell(), origin.at)).unwrap();
            inserted = true;
        }
    };
    assert!(inserted);
    assert!(matches!(result, Err(Error::Raced)));
}

#[test]
fn cli_never_probes_or_publishes_partial_savings() {
    use bucket_cell::s3_server::{BUCKET, S3Server};
    use std::process::Command;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let server = S3Server::start(None);
        let bucket = server.bucket("explain");
        bucket_cell::identity::format(&*bucket, &Default::default()).await.unwrap();
        let cell = test_cell(1);
        let (writer, origin) =
            testing::versioned(&bucket, cell, vec![(ExtentId::new(cell.id, 1), vec![2; 4096])])
                .await;
        writer.checkpoint().await.unwrap();
        writer.state_now().await.unwrap();
        let private_key = evidence::write(
            &*bucket,
            Of { origin, tenant: 87654 },
            &[Unit { extent: ExtentId::new(cell.id, 1), mib: 0, first: 1 }],
            testing::encrypting(cell),
        )
        .await
        .unwrap();
        let run = |extra: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_cladefs-gc"))
                .env_clear()
                .envs(server.options().into_iter().map(|(k, v)| (k.to_ascii_uppercase(), v)))
                .arg(format!("s3://{BUCKET}/explain"))
                .args(["--explain", "1/1", "--drop-version", "a"])
                .args(extra)
                .output()
                .unwrap()
        };
        let unchanged = bucket.list("").await.unwrap();
        let writes = || {
            let requests = server.requests();
            ["put", "delete", "delete-objects"]
                .map(|op| requests.get(op).copied().unwrap_or_default())
        };
        let before = writes();
        let ok = run(&[]);
        assert!(ok.status.success(), "{ok:?}");
        let json: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
        assert_eq!(json["drop"]["logical_bytes"], 4096);
        assert!(!String::from_utf8_lossy(&ok.stdout).contains(&private_key));
        let recording =
            json["objects"].as_array().unwrap().iter().find(|o| o["kind"] == "evidence").unwrap();
        assert!(recording["key"].is_null());
        assert_eq!(json["drop"]["reclaimable_bytes"], recording["bytes"]);
        assert!(!run(&["--delete-tenant", "1"]).status.success());
        assert_eq!(bucket.list("").await.unwrap(), unchanged);
        assert_eq!(writes(), before);

        let failed = |why: &str| {
            let result = run(&[]);
            assert!(!result.status.success() && result.stdout.is_empty(), "{result:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains(why), "{result:?}");
        };
        let data = writer.state().extents.values().next().unwrap().key.clone();
        bucket.delete(&data).await.unwrap();
        failed("missing recovery object");
        server.answering(Some(403));
        failed("refuses");
    });
}

/// A bucket at a storage version this build doesn't read is refused by every command, naming the
/// one that converts it (hotbed question 744). One it reads, which may hold cells older builds left
/// (question 742), is gone over past those, of which a sweep deletes nothing, collecting those of its
/// own. A bucket of no cladefs's is refused, whatever the command.
#[test]
fn the_cli_goes_past_an_older_builds_cells_and_refuses_a_foreign_bucket() {
    use bucket_cell::bucket::PutMode;
    use bucket_cell::s3_server::{BUCKET, S3Server};
    use std::process::Command;

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let server = S3Server::start(None);
        let run = |prefix: &str, args: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_cladefs-gc"))
                .env_clear()
                .envs(server.options().into_iter().map(|(k, v)| (k.to_ascii_uppercase(), v)))
                .arg(format!("s3://{BUCKET}/{prefix}"))
                .args(args)
                .output()
                .unwrap()
        };

        // As a build of storage version 9 left it: its metadata's fields, and a cell's record, of
        // which this build knows no more than the format, first in it.
        let bucket = server.bucket("old");
        let metadata = br#"{"format":1,"storage":9,"fxfs":66,"storage_versions":[6,9]}"#;
        let put = async |key: &str, bytes: Vec<u8>| {
            bucket.put(key, bytes.into(), PutMode::Create).await.unwrap();
        };
        put(layout::METADATA, metadata.to_vec()).await;
        let old = CellId { tenant: 1, id: 7 };
        let record = [&41u32.to_le_bytes()[..], &[0xff; 40]].concat();
        put(&layout::head(old), record).await;
        put(&format!("{}segments/0000000000001.0000000000001", old.prefix()), vec![1; 64]).await;
        put(&layout::segment(old, 1, 1), vec![1; 64]).await;
        // Another of its cells, whose record is gone: only its states say whose format it is.
        let headless = CellId { tenant: 1, id: 8 };
        let state = [&44u32.to_le_bytes()[..], &[0xff; 40]].concat();
        put(&layout::state(headless, 3, 0), state).await;
        put(&layout::segment(headless, 1, 2), vec![1; 64]).await;
        let theirs = bucket.list(&old.prefix()).await.unwrap();
        let headless_theirs = bucket.list(&headless.prefix()).await.unwrap();
        // A cell of this build's, deleted.
        let ours = CellId { tenant: 1, id: 9 };
        lifecycle::create(&*bucket, ours, 10).await.unwrap();
        lifecycle::delete(&*bucket, ours, 11, 1).await.unwrap();

        let commands = [&["--cells"][..], &["--usage"], &["--dry-run"], &[]];
        for args in commands {
            let refused = run("old", args);
            let stderr = String::from_utf8_lossy(&refused.stderr);
            assert!(!refused.status.success(), "args {args:?} went over a bucket it can't read");
            assert!(stderr.contains("cladefsctl sweep-storage"), "args {args:?}: {stderr}");
        }
        let latest = formats::gates::CURRENT_STORAGE;
        let raised = br#"{"format":1,"storage":LATEST,"storage_versions":[6,9,LATEST]}"#;
        let raised = std::str::from_utf8(raised).unwrap().replace("LATEST", &latest.to_string());
        bucket.put(layout::METADATA, raised.into(), PutMode::Overwrite).await.unwrap();
        for args in commands {
            let out = run("old", args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "args {args:?}: {stderr}");
            assert!(stderr.contains("storage versions 6, 9"), "args {args:?}: {stderr}");
            assert_eq!(bucket.list(&old.prefix()).await.unwrap(), theirs, "args {args:?}");
            let kept = bucket.list(&headless.prefix()).await.unwrap();
            assert_eq!(kept, headless_theirs, "args {args:?}");
        }
        assert!(bucket_cell::head::get(&*bucket, ours).await.unwrap().is_none(), "ours stayed");
        let refused = lifecycle::delete(&*bucket, old, 11, 1).await;
        assert_eq!(refused, Err(Error::Format { cell: old, format: 41 }));
        assert_eq!(bucket.list(&old.prefix()).await.unwrap(), theirs);

        let foreign = server.bucket("foreign");
        foreign.put("some-object", b"x".to_vec().into(), PutMode::Create).await.unwrap();
        for args in [&[][..], &["--cells"], &["--usage"], &["--dry-run"]] {
            let out = run("foreign", args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "args {args:?} took a foreign bucket");
            assert!(stderr.contains("it is no bucket of cladefs's"), "args {args:?}: {stderr}");
        }
        assert_eq!(foreign.list("").await.unwrap().len(), 1, "written to");
    });
}

/// Writes what a fork of `origin`'s to `child` leaves in the bucket: the child's head, live, then its
/// reference under its parent.
async fn put_fork(bucket: &impl Bucket, origin: Origin, child: CellId) {
    use bucket_cell::bucket::PutMode;
    use bucket_cell::record::Made;
    let record = layout::Record::of(&layout::Head::of(Made::Clone(origin), 1)).encode().unwrap();
    bucket.put(&layout::head(child), record.into(), PutMode::Create).await.unwrap();
    let reference = layout::encode(&layout::Reference::of(1));
    let key = layout::reference(origin.parent, origin.at, child);
    bucket.put(&key, reference.into(), PutMode::Create).await.unwrap();
}

/// Retires the reference of `origin`'s fork to `child`, as its passes do once it is deleted.
async fn retire_fork(bucket: &impl Bucket, origin: Origin, child: CellId) {
    bucket.delete(&layout::reference(origin.parent, origin.at, child)).await.unwrap();
    bucket.delete(&layout::head(child)).await.unwrap();
}

// One keeper of an origin gives way to another as a listing goes over them: a fork made, its key
// before those listed already, then an older one's reference retired, its key past them. The origin
// always has a reference, so the common prefix never disappears, though a listing of the keys
// themselves, a page at a time, shows neither (boards 18881, 18883, 18894).
mod handoff {
    use super::*;

    /// Where the tests' ephemeral cells are, until handed over.
    const HOST: lifecycle::OnHost = lifecycle::OnHost { incarnation: 10, copy: 0xa };

    /// Hands `cell` over from the host its head names to incarnation 42.
    async fn hand_over(bucket: &impl Bucket, cell: CellId) {
        use bucket_cell::head::handover::{Offer, Target, move_cell};
        let head = bucket_cell::head::get(bucket, cell).await.unwrap().unwrap();
        let target = Target { holder: 42, token: 0, copy: 0xb };
        move_cell(bucket, cell, &Offer::of(&head).unwrap(), target).await.unwrap();
    }
    use bucket_cell::bucket::{
        ByteRange, Error, Listing, Meta, Object, Page, PutMode, Refusal, Version,
    };
    use futures::future::BoxFuture;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    /// A bucket where something befalls `cell` beside its caller's requests.
    struct Beside {
        inner: Arc<Direct>,
        cell: CellId,
        /// What happens right before its host, [`HOST`], is looked for among those decommissioned,
        /// the first time.
        meanwhile: Mutex<Option<BoxFuture<'static, ()>>>,
        /// Its record's writes refused, for as long as it is set.
        frozen: AtomicBool,
    }

    impl Beside {
        fn new(inner: &Arc<Direct>, cell: CellId) -> Self {
            let (meanwhile, frozen) = (Mutex::new(None), AtomicBool::new(false));
            Self { inner: Arc::clone(inner), cell, meanwhile, frozen }
        }

        fn meanwhile(
            inner: &Arc<Direct>,
            cell: CellId,
            happens: impl Future<Output = ()> + Send + 'static,
        ) -> Self {
            Self { meanwhile: Mutex::new(Some(Box::pin(happens))), ..Self::new(inner, cell) }
        }

        /// Handed over to incarnation 42 meanwhile.
        fn handing_over(inner: &Arc<Direct>, cell: CellId) -> Self {
            let bucket = Arc::clone(inner);
            Self::meanwhile(inner, cell, async move { hand_over(&*bucket, cell).await })
        }
    }

    impl Bucket for Beside {
        fn ratchet(&self) -> &formats::Ratchet {
            self.inner.ratchet()
        }
        fn ratchet_shared(&self) -> Arc<formats::Ratchet> {
            self.inner.ratchet_shared()
        }

        async fn list(&self, prefix: &str) -> Result<Vec<Meta>, Error> {
            self.inner.list(prefix).await
        }
        async fn list_delimited(&self, prefix: &str, page: Page<'_>) -> Result<Listing, Error> {
            self.inner.list_delimited(prefix, page).await
        }
        async fn get(&self, key: &str) -> Result<Object, Error> {
            self.inner.get(key).await
        }
        async fn head(&self, key: &str) -> Result<Meta, Error> {
            if key == layout::decommissioned(0, HOST.incarnation) {
                let meanwhile = self.meanwhile.lock().unwrap().take();
                if let Some(meanwhile) = meanwhile {
                    meanwhile.await;
                }
            }
            self.inner.head(key).await
        }
        async fn get_range(&self, key: &str, range: ByteRange) -> Result<Vec<u8>, Error> {
            self.inner.get_range(key, range).await
        }
        async fn put(
            &self,
            key: &str,
            bytes: bytes::Bytes,
            mode: PutMode,
        ) -> Result<Version, Error> {
            if key == layout::head(self.cell) && self.frozen.load(SeqCst) {
                return Err(Error::Refused(Refusal::Denied));
            }
            self.inner.put(key, bytes, mode).await
        }
        async fn delete(&self, key: &str) -> Result<(), Error> {
            self.inner.delete(key).await
        }
        fn now(&self) -> u64 {
            self.inner.now()
        }
        async fn stopping(&self) {
            self.inner.stopping().await
        }
    }

    /// The extent that [`landed`]'s cell has.
    fn landed_extent(cell: CellId) -> ExtentId {
        ExtentId::new(cell.id, 1)
    }

    /// `cell`, ephemeral on [`HOST`], its promotion's cut-over cut short between its two writes: its
    /// state landed, and its record not. As the host that was lost there last had its record.
    async fn landed(inner: &Arc<Direct>, cell: CellId) -> bucket_cell::head::Held {
        land(uploaded(inner, cell).await).await;
        let held = bucket_cell::head::read(&**inner, cell).await.unwrap();
        let head = bucket_cell::head::get(&**inner, cell).await.unwrap().unwrap();
        assert!(head.end > 0 && head.promoting == Some(HOST.incarnation), "{head:?}");
        held.into_held().unwrap().unwrap()
    }

    /// Makes the first of the two writes of the cut-over of `uploaded`'s cell, and no second.
    async fn land((bucket, writer): (Arc<Beside>, Writer<Beside>)) {
        bucket.frozen.store(true, SeqCst);
        writer.acknowledge_with_checkpoint(&Default::default(), 5).await.unwrap_err();
    }

    /// `cell`, ephemeral on [`HOST`], its data uploaded by its promotion, which is yet to cut over.
    async fn uploaded(inner: &Arc<Direct>, cell: CellId) -> (Arc<Beside>, Writer<Beside>) {
        use bucket_cell::{cell::Kind, head, keys};
        lifecycle::create_ephemeral(&**inner, cell, 99, Kind::Disk, HOST, None).await.unwrap();
        let none = lifecycle::PromoteKeys {
            owner: 99,
            kek: None,
            deks: Vec::new(),
            inherited: Vec::new(),
        };
        lifecycle::promote_ephemeral(&**inner, cell, Kind::Disk, None, HOST, &none).await.unwrap();
        let bucket = Arc::new(Beside::new(inner, cell));
        let taking = head::Taking {
            holder: 7,
            kind: Some(Kind::Disk),
            for_promotion: true,
            ..head::Taking::default()
        };
        let read = head::read(&*bucket, cell).await.unwrap();
        let kms = keys::testing::host_kms();
        let (held, keys) = keys::taking(&*bucket, &kms, cell, read, taking).await.unwrap();
        let ring = keys::ring(&*bucket, &keys, cell, &held.head, true).await.unwrap();
        let writer = Writer::holding(Arc::clone(&bucket), cell, held, None, ring).await.unwrap();
        let commit = Commit {
            tag: 1,
            capacity: Some(1 << 40),
            extents: vec![(landed_extent(cell), vec![7; 4096])],
            ..Commit::default()
        };
        let closed = SegmentBuilder::from(commit).close(&mut writer.chain());
        let segment = writer.add_segment(closed.frame(writer.keys().encrypting())).unwrap();
        writer.upload(segment).await.unwrap();
        (bucket, writer)
    }

    // Board 19664: a promotion's cut-over is two writes, the cell's state and its record. A host
    // lost between them left a cell whose data is all in the bucket, and which no one could take,
    // finish, nor delete: the collector took it for promoted, everyone else for promoting.
    #[test]
    fn a_dead_hosts_landed_promotion_is_finished() {
        block_on(async {
            let inner = Arc::new(Direct(SimBucket::new()));
            let cell = test_cell(4);
            let lost = landed(&inner, cell).await;
            let gc = Collector::new();
            let read = || async { bucket_cell::head::get(&*inner, cell).await.unwrap().unwrap() };
            let before = read().await;

            // Its host may be back, and finish: the cell is no one else's until it is given up on.
            gc.collect_cell(&*inner, cell, 81).await.unwrap();
            assert_eq!(read().await, before);
            let early = testing::take(&*inner, cell, 77, 9).await;
            assert!(matches!(early, Err(bucket_cell::Error::Stale)), "{early:?}");

            lifecycle::decommission(&*inner, &BTreeSet::from([0]), HOST.incarnation).await.unwrap();
            let dry = gc.dry_run_cell(&*inner, cell).await.unwrap();
            assert_eq!(read().await, before, "a dry run wrote");
            gc.collect_cell(&*inner, cell, 82).await.unwrap();
            let after = read().await;
            let finished = layout::Head {
                promoting: None,
                copy: None,
                swaps: before.swaps + 1,
                ..before.clone()
            };
            assert_eq!(after, finished);
            for doomed in dry.doomed {
                assert!(!inner.0.keys().contains(&doomed.key), "{} was not doomed", doomed.key);
            }

            // The lost host's own second write, late, finds that another came first.
            let late = layout::Head { promoting: None, token: 5, ..lost.head.clone() };
            let late = bucket_cell::head::swap(&*inner, cell, &lost, late).await;
            assert!(matches!(late, Err(bucket_cell::Error::Fenced)), "{late:?}");

            // Any host's now, at the first token there is, and whole, whatever passes go over it.
            gc.collect_cell(&*inner, cell, 83).await.unwrap();
            let writer = Writer::open(Arc::clone(&inner), cell, 78, 1).await.unwrap();
            assert!(writer.state().extents.contains_key(&landed_extent(cell)));
            drop(writer);
            lifecycle::delete(&*inner, cell, 79, 1).await.unwrap();
            assert!(read().await.deleted());
        });
    }

    // The same, its state landing between the collector's read of the cell and its look whether the
    // host is dead: no write of the record, so the collector's own, conditional on that alone, would
    // end the cell.
    #[test]
    fn a_promotion_landing_beside_the_collector_is_not_ended() {
        block_on(async {
            for dry in [false, true] {
                let inner = Arc::new(Direct(SimBucket::new()));
                let cell = test_cell(4);
                let uploaded = uploaded(&inner, cell).await;
                let host = BTreeSet::from([0]);
                lifecycle::decommission(&*inner, &host, HOST.incarnation).await.unwrap();
                let bucket = Beside::meanwhile(&inner, cell, land(uploaded));
                let read =
                    || async { bucket_cell::head::get(&*inner, cell).await.unwrap().unwrap() };
                match dry {
                    true => {
                        let dry = Collector::new().dry_run_cell(&bucket, cell).await.unwrap();
                        assert!(dry.doomed.is_empty(), "{:?}", dry.doomed);
                    }
                    false => drop(Collector::new().collect_cell(&bucket, cell, 81).await),
                }
                let head = read().await;
                assert!(head.end > 0 && !head.deleted(), "{head:?}");
                Collector::new().collect_cell(&*inner, cell, 82).await.unwrap();
                let writer = Writer::open(Arc::clone(&inner), cell, 78, 1).await.unwrap();
                assert!(writer.state().extents.contains_key(&landed_extent(cell)));
            }
        });
    }

    // The same, handed over to a live host as the collector looks whether its host is dead: that
    // host's to finish.
    #[test]
    fn a_landed_promotion_handed_over_beside_the_collector_is_its_new_hosts() {
        block_on(async {
            let inner = Arc::new(Direct(SimBucket::new()));
            let cell = test_cell(4);
            landed(&inner, cell).await;
            lifecycle::decommission(&*inner, &BTreeSet::from([0]), HOST.incarnation).await.unwrap();
            let bucket = Beside::handing_over(&inner, cell);
            let _ = bucket_cell::collector::collect_cell(&bucket, cell, 81).await;
            let head = bucket_cell::head::get(&*inner, cell).await.unwrap().unwrap();
            assert_eq!((head.promoting, head.copy), (Some(42), Some(0xb)), "{head:?}");
        });
    }

    /// The child of the fork that keeps the origin at first.
    const OLDER: CellId = test_cell(6);
    /// That of the fork that keeps it after, its reference's key before the other's.
    const NEWER: CellId = test_cell(4);

    /// A bucket whose first listing of `split` spans a handoff of `origin` from [`OLDER`]'s fork to
    /// [`NEWER`]'s: its second page is listed once the handoff is done.
    struct Pages {
        inner: Arc<Direct>,
        origin: Origin,
        split: String,
    }

    impl Bucket for Pages {
        fn ratchet(&self) -> &formats::Ratchet {
            self.inner.ratchet()
        }
        fn ratchet_shared(&self) -> Arc<formats::Ratchet> {
            self.inner.ratchet_shared()
        }

        async fn list(&self, prefix: &str) -> Result<Vec<Meta>, Error> {
            let mut first = self.inner.list(prefix).await?;
            let o = self.origin;
            let old = layout::reference(o.parent, o.at, OLDER);
            if prefix == self.split && first.iter().any(|m| m.key == old) {
                first.retain(|m| m.key != old);
                put_fork(&*self.inner, o, NEWER).await;
                retire_fork(&*self.inner, o, OLDER).await;
                first.extend(self.inner.list(prefix).await?.into_iter().filter(|m| m.key == old));
            }
            Ok(first)
        }

        async fn list_delimited(&self, prefix: &str, page: Page<'_>) -> Result<Listing, Error> {
            self.inner.list_delimited(prefix, page).await
        }

        async fn get(&self, key: &str) -> Result<Object, Error> {
            self.inner.get(key).await
        }

        async fn head(&self, key: &str) -> Result<Meta, Error> {
            self.inner.head(key).await
        }

        async fn get_range(&self, key: &str, range: ByteRange) -> Result<Vec<u8>, Error> {
            self.inner.get_range(key, range).await
        }

        async fn put(
            &self,
            key: &str,
            bytes: bytes::Bytes,
            mode: PutMode,
        ) -> Result<Version, Error> {
            self.inner.put(key, bytes, mode).await
        }

        async fn delete(&self, key: &str) -> Result<(), Error> {
            self.inner.delete(key).await
        }

        fn now(&self) -> u64 {
            self.inner.now()
        }

        async fn stopping(&self) {
            self.inner.stopping().await
        }
    }

    async fn setup_with_writer(relist: bool) -> (Writer<Direct>, Pages) {
        let sim = SimBucket::new();
        let inner = Arc::new(Direct(sim.clone()));
        let cell = test_cell(1);
        let (writer, origin) = image(&inner, cell, &[VERSION]).await;
        put_fork(&*inner, origin, OLDER).await;
        let pin_at = if relist { origin.at } else { origin.at + 1 };
        reader_pin::ReaderPin::acquire(&*inner, cell, pin_at).await.unwrap();
        sim.advance(reader_pin::PIN_STALE + 1);
        writer.drop_versions(&BTreeSet::from([VERSION])).await.unwrap();
        let split = if relist { layout::origin(cell, origin.at) } else { layout::references(cell) };
        (writer, Pages { inner, origin, split })
    }

    async fn setup(relist: bool) -> Pages {
        setup_with_writer(relist).await.1
    }

    #[test]
    fn stale_pin_relist_preserves_a_handed_off_origin() {
        block_on(async {
            let pages = setup(true).await;
            let cell = pages.origin.parent;
            let checkpoint = pages
                .inner
                .0
                .keys()
                .into_iter()
                .find(|key| {
                    matches!(layout::kind(key), layout::Kind::Checkpoint { segment, .. }
                    if segment == pages.origin.at)
                })
                .unwrap();
            bucket_cell::collector::collect_cell(&pages, cell, 81).await.unwrap();
            assert!(pages.inner.0.keys().contains(&checkpoint), "lost {checkpoint}");
            // A new pass must still recover the origin through its surviving reference.
            bucket_cell::collector::collect_cell(&*pages.inner, cell, 82).await.unwrap();
        });
    }

    #[test]
    fn referenced_at_includes_pins_and_unrecognized_keepers() {
        block_on(async {
            let sim = SimBucket::new();
            let bucket = Direct(sim);
            let cell = test_cell(1);
            reader_pin::ReaderPin::acquire(&bucket, cell, 1).await.unwrap();
            let unknown = format!("{}future", layout::origin(cell, 2));
            bucket.put(&unknown, bytes::Bytes::new(), PutMode::Create).await.unwrap();
            let held = bucket_cell::cleanup::list_refs(&bucket, cell).await.unwrap().ats;
            assert_eq!(held, BTreeSet::from([1, 2]));
        });
    }

    #[test]
    fn referenced_at_includes_a_handed_off_origin() {
        block_on(async {
            let pages = setup(false).await;
            let held =
                bucket_cell::cleanup::list_refs(&pages, pages.origin.parent).await.unwrap().ats;
            assert!(held.contains(&pages.origin.at));
        });
    }

    /// Board 18874, `spec_models::bucket`'s rule `writer_prefixes`: a writer inline cleanup round
    /// over a paged `<C>refs/` listing must list by delimiter so a concurrent handoff across
    /// pages never hides the origin and deletes its checkpoint or data.
    #[test]
    fn writer_inline_cleanup_preserves_a_handed_off_origin() {
        block_on(async {
            let (writer, pages) = setup_with_writer(false).await;
            let cell = pages.origin.parent;
            let checkpoint = pages
                .inner
                .0
                .keys()
                .into_iter()
                .find(|key| {
                    matches!(layout::kind(key), layout::Kind::Checkpoint { segment, .. }
                        if segment == pages.origin.at)
                })
                .unwrap();
            let snapshot = writer.cleanup_snapshot().expect("writer state is counted");
            assert!(snapshot.has_potential_doomed(cell));
            let listed = bucket_cell::cleanup::list_refs(&pages, cell).await.unwrap();
            assert!(
                listed.unrecognized.is_none(),
                "unexpected unrecognized ref: {:?}",
                listed.unrecognized
            );
            let mut keep_ats = listed.ats;
            keep_ats.extend(snapshot.counted.head.versions.iter().map(|v| v.at));
            let mut origins = BTreeMap::new();
            for at in keep_ats {
                let keep = bucket_cell::cleanup::recover_origin(
                    &pages,
                    &writer,
                    &snapshot.counted.head,
                    at,
                )
                .await
                .unwrap();
                origins.insert(at, Arc::new(keep));
            }
            bucket_cell::cleanup::delete_doomed(&pages, &writer, &snapshot, &origins).await;
            assert!(
                pages.inner.0.keys().contains(&checkpoint),
                "writer inline cleanup deleted live origin checkpoint {checkpoint}"
            );
            let recovered = bucket_cell::recover(&*pages.inner, test_cell(4), Some(pages.origin))
                .await
                .unwrap();
            assert_eq!(recovered.state.extents.len(), 4);
        });
    }

    // The collector goes by the incarnation `<child>head` names: one handed over to 42 outlives its
    // source's decommissioning, and is abandoned once 42 is decommissioned.
    #[test]
    fn a_cell_handed_over_goes_with_its_target_not_its_source() {
        block_on(async {
            let sim = SimBucket::new();
            let inner = Arc::new(Direct(sim));
            let parent = test_cell(1);
            let child = test_cell(4);
            let (_, origin) = image(&inner, parent, &[VERSION]).await;
            lifecycle::fork_ephemeral(
                &*inner,
                child,
                VERSION,
                origin,
                99,
                bucket_cell::cell::Kind::Disk,
                (HOST, bucket_cell::keys::Parents::Held(&bucket_cell::keys::Ring::keyless())),
            )
            .await
            .unwrap();
            let keys = lifecycle::PromoteKeys {
                owner: 99,
                kek: None,
                deks: Vec::new(),
                inherited: Vec::new(),
            };
            lifecycle::promote_ephemeral(
                &*inner,
                child,
                bucket_cell::cell::Kind::Disk,
                Some(origin),
                HOST,
                &keys,
            )
            .await
            .unwrap();
            hand_over(&*inner, child).await;
            lifecycle::decommission(&*inner, &BTreeSet::from([0]), 10).await.unwrap();
            bucket_cell::collector::collect_cell(&*inner, child, 81).await.unwrap();
            let head = bucket_cell::head::get(&*inner, child).await.unwrap().unwrap();
            assert!(!head.deleted(), "{child}'s head was abandoned while its host 42 is live");
            lifecycle::decommission(&*inner, &BTreeSet::from([0]), 42).await.unwrap();
            bucket_cell::collector::collect_cell(&*inner, child, 82).await.unwrap();
            let head = bucket_cell::head::get(&*inner, child).await.unwrap();
            assert!(
                head.as_ref().is_none_or(|h| h.deleted()),
                "head of a decommissioned host was not abandoned: {head:?}"
            );
        });
    }

    // Board 18894: collector::needing flat-lists <parent>/refs/<at>/ when an origin's state is
    // lost; a keeper handed off across pages returns empty so needing returns Ok(None),
    // letting the pass treat the lost origin as satisfied and delete remaining objects.
    #[test]
    fn needing_preserves_a_handed_off_keeper_of_a_lost_origin() {
        block_on(async {
            let sim = SimBucket::new();
            let inner = Arc::new(Direct(sim.clone()));
            let parent = test_cell(1);
            lifecycle::delete(&*inner, parent, 1, 1).await.unwrap();
            let segment = layout::segment(parent, 0, 1);
            inner.put(&segment, bytes::Bytes::from_static(&[1]), PutMode::Create).await.unwrap();
            let origin = Origin { parent, at: 1, epoch: 1 };
            put_fork(&*inner, origin, OLDER).await;
            let pages = Pages {
                inner: Arc::clone(&inner),
                origin,
                split: layout::origin(parent, origin.at),
            };
            let result = bucket_cell::collector::collect_cell(&pages, parent, 81).await;
            assert!(
                matches!(result, Err(bucket_cell::Error::Lost(_))),
                "expected Error::Lost for lost origin under live handoff, got {result:?}"
            );
            assert!(
                inner.0.keys().contains(&segment),
                "collector deleted {segment} while lost origin had a live handoff"
            );
        });
    }

    // Board 19163: an origin whose state is lost, referred to only by children that hold nothing
    // (a fork never made, live or given up on; a deleted clone nothing reads through), is lost to
    // no one. Its cell's pass reports no loss and leaves the cell whole, the references theirs to
    // retire; any child that may live on the origin, or any other keeper beside them, and it is
    // lost as before. A reference its child's pass retired already, written again since, no pass
    // of the child's comes back for: the cell's own pass deletes it, stale, awaiting nothing
    // (review 1519 finding 6428).
    #[test]
    fn lost_origin_only_children_holding_nothing_refer_to_is_left_whole() {
        use bucket_cell::record::Made;

        async fn put_head(bucket: &Direct, child: CellId, made: Made, deleted: bool) {
            let mut record = layout::Record::of(&layout::Head::of(made, 1));
            if deleted {
                record.epoch = layout::Head::FINAL;
                record.token = u64::MAX;
            }
            let bytes = record.encode().unwrap();
            bucket.put(&layout::head(child), bytes.into(), PutMode::Create).await.unwrap();
        }

        block_on(async {
            let parent = test_cell(1);
            let origin = Origin { parent, at: 1, epoch: 1 };
            let forking = Made::Forking { origin, version: 7 };
            let grandchild = layout::reference(test_cell(4), 2, test_cell(5));
            let pin = layout::reader_pin(parent, origin.at, 11);
            let mark = layout::retired(parent, origin.at, test_cell(4));
            #[derive(Clone, Copy, Debug, PartialEq)]
            enum Pass {
                /// It leaves its cell whole, reporting no loss.
                Whole,
                /// It reports the origin lost, its cell whole.
                Lost,
                /// It deletes the reference, stale, and nothing else.
                Retires,
            }
            // Each case: the child's head, whether deleted; a key written beside; what the pass
            // does.
            let cases: [(&str, Made, bool, Option<&str>, Pass); 7] = [
                ("a fork given up on", forking, true, None, Pass::Whole),
                ("a fork being made", forking, false, None, Pass::Whole),
                ("a deleted clone", Made::Clone(origin), true, None, Pass::Whole),
                (
                    "a deleted clone read through",
                    Made::Clone(origin),
                    true,
                    Some(&grandchild),
                    Pass::Lost,
                ),
                ("a live clone", Made::Clone(origin), false, None, Pass::Lost),
                ("a fork given up on beside a reader", forking, true, Some(&pin), Pass::Lost),
                (
                    "a fork given up on, retired, written again",
                    forking,
                    true,
                    Some(&mark),
                    Pass::Retires,
                ),
            ];
            for (case, made, deleted, beside, pass) in cases {
                let sim = SimBucket::new();
                let bucket = Direct(sim.clone());
                let child = test_cell(4);
                lifecycle::delete(&bucket, parent, 1, 1).await.unwrap();
                let segment = layout::segment(parent, 0, 1);
                bucket
                    .put(&segment, bytes::Bytes::from_static(&[1]), PutMode::Create)
                    .await
                    .unwrap();
                put_head(&bucket, child, made, deleted).await;
                let reference = layout::reference(parent, origin.at, child);
                bucket.put(&reference, bytes::Bytes::new(), PutMode::Create).await.unwrap();
                if let Some(beside) = beside {
                    bucket.put(beside, bytes::Bytes::new(), PutMode::Create).await.unwrap();
                }
                let mut before: BTreeSet<String> = bucket.0.keys().into_iter().collect();
                let result = bucket_cell::collector::collect_cell(&bucket, parent, 81).await;
                match (pass, result) {
                    (Pass::Lost, Err(bucket_cell::Error::Lost(_))) => {}
                    (Pass::Whole, Ok(report)) => assert_eq!(
                        (report.skipped, report.deleted, report.retired),
                        (1, 0, 0),
                        "{case}: {report:?}"
                    ),
                    (Pass::Retires, Ok(report)) => {
                        assert_eq!(
                            (report.skipped, report.deleted, report.retired),
                            (0, 0, 1),
                            "{case}: {report:?}"
                        );
                        assert!(before.remove(&reference), "{case}: {reference} was there");
                    }
                    (_, result) => panic!("{case}: {pass:?}, the pass {result:?}"),
                }
                let after: BTreeSet<String> = bucket
                    .0
                    .keys()
                    .into_iter()
                    .filter(|key| *key != layout::collector_lease(parent))
                    .collect();
                assert_eq!(after, before, "{case}: the pass deleted nothing else");
                match pass {
                    Pass::Lost => continue,
                    // The child's pass having retired its reference, the parent's goes on.
                    Pass::Whole => bucket.delete(&reference).await.unwrap(),
                    Pass::Retires => {}
                }
                bucket_cell::collector::collect_cell(&bucket, parent, 82).await.unwrap();
                assert!(!bucket.0.keys().contains(&segment), "{case}: {segment} collected");
            }
        });
    }

    /// Blind-spot closure (boards 18881, 18894): a small-page bucket fake that paginates EVERY
    /// `list` and EVERY `list_delimited` at `page_size` entries per page (re-querying the live
    /// store after the cursor key on each page) and executes queued concurrent handoffs whenever
    /// any listing's cursor advances between `new_key` and `old_key` — without hard-coding a
    /// target prefix or synthetically stripping keys.
    struct PagedBucket {
        inner: Arc<Direct>,
        page_size: usize,
        handoffs: std::sync::Mutex<std::collections::VecDeque<PagedHandoff>>,
    }

    /// The fork of `origin` to `from` gives way to one to `to`, whose key is before it.
    struct PagedHandoff {
        origin: Origin,
        from: CellId,
        to: CellId,
    }

    impl PagedHandoff {
        fn old_key(&self) -> String {
            layout::reference(self.origin.parent, self.origin.at, self.from)
        }

        fn new_key(&self) -> String {
            layout::reference(self.origin.parent, self.origin.at, self.to)
        }

        async fn run(self, inner: &Direct) {
            put_fork(inner, self.origin, self.to).await;
            retire_fork(inner, self.origin, self.from).await;
        }
    }

    /// References of forks retired already, written again since, which keep nothing, and are deleted
    /// by a pass that goes through: between those of [`PagedHandoff`]s.
    async fn put_dead_forks(inner: &Direct, origin: Origin) {
        for child in [41, 43].map(test_cell) {
            let mark = layout::retired(origin.parent, origin.at, child);
            inner.put(&mark, bytes::Bytes::new(), PutMode::Create).await.unwrap();
            let key = layout::reference(origin.parent, origin.at, child);
            inner.put(&key, bytes::Bytes::new(), PutMode::Create).await.unwrap();
        }
    }

    fn two_handoffs(origin: Origin) -> [PagedHandoff; 2] {
        [(44, 42), (42, 40)].map(|(from, to)| PagedHandoff {
            origin,
            from: test_cell(from),
            to: test_cell(to),
        })
    }

    impl PagedBucket {
        fn new(
            inner: Arc<Direct>,
            page_size: usize,
            handoffs: impl IntoIterator<Item = PagedHandoff>,
        ) -> Self {
            Self {
                inner,
                page_size: page_size.max(1),
                handoffs: std::sync::Mutex::new(handoffs.into_iter().collect()),
            }
        }

        async fn maybe_handoff(&self, cursor: &str) {
            let fire = {
                let mut queue = self.handoffs.lock().unwrap();
                let should_fire = queue.front().is_some_and(|h| {
                    let new_k = h.new_key();
                    let old_k = h.old_key();
                    cursor >= new_k.as_str() && cursor < old_k.as_str()
                });
                if should_fire { queue.pop_front() } else { None }
            };
            if let Some(handoff) = fire {
                handoff.run(&self.inner).await;
            }
        }
    }

    impl Bucket for PagedBucket {
        fn ratchet(&self) -> &formats::Ratchet {
            self.inner.ratchet()
        }
        fn ratchet_shared(&self) -> Arc<formats::Ratchet> {
            self.inner.ratchet_shared()
        }

        async fn list(&self, prefix: &str) -> Result<Vec<Meta>, Error> {
            let mut out = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let mut page: Vec<Meta> = self
                    .inner
                    .list(prefix)
                    .await?
                    .into_iter()
                    .filter(|m| after.as_deref().is_none_or(|a| m.key.as_str() > a))
                    .collect();
                page.sort_by(|a, b| a.key.cmp(&b.key));
                let truncated = page.len() > self.page_size;
                page.truncate(self.page_size);
                let last = page.last().map(|m| m.key.clone());
                out.extend(page);
                if !truncated {
                    break;
                }
                let cursor = last.unwrap();
                self.maybe_handoff(&cursor).await;
                after = Some(cursor);
            }
            Ok(out)
        }

        async fn list_delimited(&self, prefix: &str, page: Page<'_>) -> Result<Listing, Error> {
            let capped = Page { after: page.after, max: page.max.min(self.page_size).max(1) };
            let listing = self.inner.list_delimited(prefix, capped).await?;
            if let Some(cursor) = listing.next.as_deref() {
                self.maybe_handoff(cursor).await;
            }
            Ok(listing)
        }

        async fn get(&self, key: &str) -> Result<Object, Error> {
            self.inner.get(key).await
        }

        async fn head(&self, key: &str) -> Result<Meta, Error> {
            self.inner.head(key).await
        }

        async fn get_range(&self, key: &str, range: ByteRange) -> Result<Vec<u8>, Error> {
            self.inner.get_range(key, range).await
        }

        async fn put(
            &self,
            key: &str,
            bytes: bytes::Bytes,
            mode: PutMode,
        ) -> Result<Version, Error> {
            self.inner.put(key, bytes, mode).await
        }

        async fn delete(&self, key: &str) -> Result<(), Error> {
            self.inner.delete(key).await
        }

        fn now(&self) -> u64 {
            self.inner.now()
        }

        async fn stopping(&self) {
            self.inner.stopping().await
        }
    }

    #[test]
    fn small_page_bucket_preserves_handoffs_across_all_paths() {
        block_on(async {
            // 1. Stale pin + multi-page refs/<at>/ listing: two queued handoffs (44 -> 42 during
            // passed::list, then 42 -> 40 if active_referenced were to flat-list refs/<at>/) with
            // references retired, 43 and 41, in between.
            {
                let sim = SimBucket::new();
                let inner = Arc::new(Direct(sim.clone()));
                let cell = test_cell(1);
                let (writer, origin) = image(&inner, cell, &[VERSION]).await;
                put_dead_forks(&inner, origin).await;
                put_fork(&*inner, origin, test_cell(44)).await;
                reader_pin::ReaderPin::acquire(&*inner, cell, origin.at).await.unwrap();
                reader_pin::ReaderPin::acquire(&*inner, cell, origin.at + 1).await.unwrap();
                sim.advance(reader_pin::PIN_STALE + 1);
                writer.drop_versions(&BTreeSet::from([VERSION])).await.unwrap();
                let checkpoint = inner
                    .0
                    .keys()
                    .into_iter()
                    .find(|key| {
                        matches!(layout::kind(key), layout::Kind::Checkpoint { segment, .. }
                            if segment == origin.at)
                    })
                    .unwrap();
                let paged = PagedBucket::new(Arc::clone(&inner), 1, two_handoffs(origin));
                bucket_cell::collector::collect_cell(&paged, cell, 81).await.unwrap();
                assert!(
                    inner.0.keys().contains(&checkpoint),
                    "lost {checkpoint} under 1-key pages"
                );
                bucket_cell::collector::collect_cell(&*inner, cell, 82).await.unwrap();
            }

            // 2. An ephemeral cell handed over to 42 stays as its source 10 is decommissioned, under
            // 1-key pages too.
            {
                let sim = SimBucket::new();
                let inner = Arc::new(Direct(sim));
                let parent = test_cell(1);
                let child = test_cell(4);
                let (_, origin) = image(&inner, parent, &[VERSION]).await;
                lifecycle::fork_ephemeral(
                    &*inner,
                    child,
                    VERSION,
                    origin,
                    99,
                    bucket_cell::cell::Kind::Disk,
                    (HOST, bucket_cell::keys::Parents::Held(&bucket_cell::keys::Ring::keyless())),
                )
                .await
                .unwrap();
                hand_over(&*inner, child).await;
                lifecycle::decommission(&*inner, &BTreeSet::from([0]), 10).await.unwrap();
                let paged = PagedBucket::new(Arc::clone(&inner), 1, []);
                bucket_cell::collector::collect_cell(&paged, child, 81).await.unwrap();
                let head = bucket_cell::head::get(&*inner, child).await.unwrap().unwrap();
                assert!(!head.deleted(), "a cell handed over was abandoned under 1-key pages");
            }

            // 3. Lost origin (`needing`) under 1-key pages: two queued handoffs (44 -> 42 during
            // passed::list, 42 -> 40 if needing were to flat-list refs/<at>/); pass 1 retires only
            // dead keepers without deleting data, and pass 2 returns Error::Lost preserving segment.
            {
                let sim = SimBucket::new();
                let inner = Arc::new(Direct(sim));
                let parent = test_cell(1);
                lifecycle::delete(&*inner, parent, 1, 1).await.unwrap();
                let segment = layout::segment(parent, 0, 1);
                inner
                    .put(&segment, bytes::Bytes::from_static(&[1]), PutMode::Create)
                    .await
                    .unwrap();
                let origin = Origin { parent, at: 1, epoch: 1 };
                put_dead_forks(&inner, origin).await;
                put_fork(&*inner, origin, test_cell(44)).await;
                let paged = PagedBucket::new(Arc::clone(&inner), 1, two_handoffs(origin));
                let _ = bucket_cell::collector::collect_cell(&paged, parent, 81).await;
                assert!(
                    inner.0.keys().contains(&segment),
                    "lost origin deleted {segment} on pass 1 under 1-key pages"
                );
                let result = bucket_cell::collector::collect_cell(&*inner, parent, 82).await;
                assert!(
                    matches!(result, Err(bucket_cell::Error::Lost(_))),
                    "expected Error::Lost on pass 2 under 1-key pages, got {result:?}"
                );
                assert!(
                    inner.0.keys().contains(&segment),
                    "lost origin deleted {segment} on pass 2 under 1-key pages"
                );
            }
        });
    }

    // Review #1467 finding 6291: a host crashes after staging promotion head + parent clone ref
    // and is decommissioned with no migration to another incarnation; child GC must abandon the
    // staged head and retire the clone ref so parent GC can reclaim the dropped version.
    #[test]
    fn abandon_promotion_reclaims_dead_staged_fork_and_parent_data() {
        block_on(async {
            let sim = SimBucket::new();
            let inner = Arc::new(Direct(sim));
            let parent = test_cell(1);
            let child = test_cell(4);
            let (writer, origin) = image(&inner, parent, &[VERSION]).await;
            lifecycle::fork_ephemeral(
                &*inner,
                child,
                VERSION,
                origin,
                99,
                bucket_cell::cell::Kind::Disk,
                (HOST, bucket_cell::keys::Parents::Held(&bucket_cell::keys::Ring::keyless())),
            )
            .await
            .unwrap();
            let keys = lifecycle::PromoteKeys {
                owner: 99,
                kek: None,
                deks: Vec::new(),
                inherited: Vec::new(),
            };
            lifecycle::promote_ephemeral(
                &*inner,
                child,
                bucket_cell::cell::Kind::Disk,
                Some(origin),
                HOST,
                &keys,
            )
            .await
            .unwrap();
            lifecycle::decommission(&*inner, &BTreeSet::from([0]), 10).await.unwrap();
            writer.drop_versions(&BTreeSet::from([VERSION])).await.unwrap();
            let checkpoint = inner
                .0
                .keys()
                .into_iter()
                .find(|key| {
                    matches!(layout::kind(key), layout::Kind::Checkpoint { segment, .. }
                        if segment == origin.at)
                })
                .unwrap();

            bucket_cell::collector::collect_cell(&*inner, child, 81).await.unwrap();
            let head = bucket_cell::head::get(&*inner, child).await.unwrap();
            assert!(
                head.as_ref().is_none_or(|h| h.deleted()),
                "dead staged promotion head was not abandoned: {head:?}"
            );
            let clone_ref = layout::reference(parent, origin.at, child);
            assert!(
                !inner.0.keys().contains(&clone_ref),
                "dead staged promotion clone ref {clone_ref} was not retired"
            );

            bucket_cell::collector::collect_cell(&*inner, parent, 82).await.unwrap();
            assert!(
                !inner.0.keys().contains(&checkpoint),
                "dropped parent checkpoint {checkpoint} stayed pinned after dead staged promotion"
            );
        });
    }

    // Review #1467 finding 6292: unrelated dead keepers must not suppress genuine live-cell
    // Error::Lost, and a zero deletion budget on a lost referred origin must return Error::Lost
    // rather than silently returning Ok(Report::default()).
    #[test]
    fn unrelated_dead_keeper_or_zero_budget_never_suppresses_lost() {
        block_on(async {
            // Case 1: live cell missing a required segment + unrelated expired reader pin on
            // another cut -> must return Err(Error::Lost).
            {
                let sim = SimBucket::new();
                let inner = Arc::new(Direct(sim.clone()));
                let cell = test_cell(1);
                let (_writer, origin) = image(&inner, cell, &[VERSION]).await;
                reader_pin::ReaderPin::acquire(&*inner, cell, origin.at + 10).await.unwrap();
                sim.advance(reader_pin::PIN_STALE + 1);
                // Delete both the live segment and checkpoint so `recover_live` genuinely fails
                // with `Error::Lost` (a checkpoint alone satisfies `recover_live`).
                for key in inner.0.keys() {
                    if matches!(
                        layout::kind(&key),
                        layout::Kind::Segment { .. } | layout::Kind::Checkpoint { .. }
                    ) {
                        inner.delete(&key).await.unwrap();
                    }
                }

                let result = bucket_cell::collector::collect_cell(&*inner, cell, 81).await;
                assert!(
                    matches!(result, Err(bucket_cell::Error::Lost(_))),
                    "live cell loss was suppressed by unrelated stale pin: {result:?}"
                );
            }

            // Case 2: lost referred origin + expired pin at that origin under zero deletion
            // budget -> must return Err(Error::Lost), never Ok(Report::default()).
            {
                let sim = SimBucket::new();
                let inner = Arc::new(Direct(sim.clone()));
                let parent = test_cell(1);
                lifecycle::delete(&*inner, parent, 1, 1).await.unwrap();
                let segment = layout::segment(parent, 0, 1);
                inner
                    .put(&segment, bytes::Bytes::from_static(&[1]), PutMode::Create)
                    .await
                    .unwrap();
                reader_pin::ReaderPin::acquire(&*inner, parent, 1).await.unwrap();
                sim.advance(reader_pin::PIN_STALE + 1);

                let collector = Collector::new()
                    .budget(Some(Arc::new(bucket_cell::collector::Budget::new(Some(0), Some(0)))));
                let result = collector.collect_cell(&*inner, parent, 81).await;
                assert!(
                    matches!(result, Err(bucket_cell::Error::Lost(_))),
                    "zero deletion budget suppressed lost referred origin: {result:?}"
                );
            }
        });
    }

    // Storage v11: collector::abandon uses the exact pre-check version of `<child>head`. If
    // ownership migrates from 10 to live 42 after `read_pass_record` and before `abandon`'s CAS,
    // the pre-check version CAS fails with `Left::Reread` instead of clobbering live 42.
    #[test]
    fn abandon_promotion_preserves_head_when_listed_incarnation_decommissions_late() {
        block_on(async {
            let sim = SimBucket::new();
            let inner = Arc::new(Direct(sim));
            let parent = test_cell(1);
            let child = test_cell(4);
            let (_, origin) = image(&inner, parent, &[VERSION]).await;
            lifecycle::fork_ephemeral(
                &*inner,
                child,
                VERSION,
                origin,
                99,
                bucket_cell::cell::Kind::Disk,
                (HOST, bucket_cell::keys::Parents::Held(&bucket_cell::keys::Ring::keyless())),
            )
            .await
            .unwrap();
            let keys = lifecycle::PromoteKeys {
                owner: 99,
                kek: None,
                deks: Vec::new(),
                inherited: Vec::new(),
            };
            lifecycle::promote_ephemeral(
                &*inner,
                child,
                bucket_cell::cell::Kind::Disk,
                Some(origin),
                HOST,
                &keys,
            )
            .await
            .unwrap();
            lifecycle::decommission(&*inner, &BTreeSet::from([0]), 10).await.unwrap();

            let wrapper = Beside::handing_over(&inner, child);
            let _ = bucket_cell::collector::collect_cell(&wrapper, child, 81).await;
            let head = bucket_cell::head::get(&*inner, child).await.unwrap().unwrap();
            assert!(
                !head.deleted() && head.promoting == Some(42),
                "concurrent handover to live 42 was clobbered by collector abandon: {head:?}"
            );
        });
    }

    // Review #1468 finding 6302: dry_run_cell must report the dead keepers that collect_cell
    // would retire on a lost referred origin rather than failing with Error::Lost.
    #[test]
    fn dry_run_matches_collect_on_lost_origin_with_dead_keeper() {
        block_on(async {
            let sim = SimBucket::new();
            let inner = Arc::new(Direct(sim.clone()));
            let parent = test_cell(1);
            lifecycle::delete(&*inner, parent, 1, 1).await.unwrap();
            let segment = layout::segment(parent, 0, 1);
            inner.put(&segment, bytes::Bytes::from_static(&[1]), PutMode::Create).await.unwrap();
            let pin = reader_pin::ReaderPin::acquire(&*inner, parent, 1).await.unwrap();
            let pin_key = pin.key().to_owned();
            sim.advance(reader_pin::PIN_STALE + 1);

            let dry = Collector::new().dry_run_cell(&*inner, parent).await.expect(
                "dry_run_cell should report dead keeper retirement rather than Error::Lost",
            );
            assert_eq!(dry.doomed.len(), 1);
            assert_eq!(dry.doomed[0].key, pin_key);
            assert!(inner.0.keys().contains(&pin_key), "dry_run_cell must not delete {pin_key}");
            assert!(inner.0.keys().contains(&segment), "dry_run_cell must not delete {segment}");
        });
    }

    // Point 1: parent lost at `at` with an unmarked fork reference of (a) a deleted child (both
    // sweep orders: child-then-parent and parent-then-child) and (b) a headless/orphan child.
    // Both must converge to a clean bucket with zero uncollected objects.
    #[test]
    fn lost_origin_with_deleted_or_headless_child_fork_ref_heals() {
        block_on(async {
            // (a) Deleted child with unmarked fork ref over lost parent origin, in both orders.
            for parent_first in [false, true] {
                let sim = SimBucket::new();
                let inner = Arc::new(Direct(sim));
                let parent = test_cell(1);
                let child = test_cell(4);
                let (_, origin) = image(&inner, parent, &[VERSION]).await;
                testing::fork_version(&*inner, child, VERSION, origin, 17).await.unwrap();
                lifecycle::delete(&*inner, child, 20, 1).await.unwrap();
                lifecycle::delete(&*inner, parent, 21, 2).await.unwrap();
                // Lose parent's origin state at `origin.at` while leaving a leftover segment.
                for key in inner.0.keys() {
                    if matches!(
                        layout::kind(&key),
                        layout::Kind::Checkpoint { cell, .. }
                            | layout::Kind::State { cell, .. }
                            | layout::Kind::Segment { cell, .. }
                            if cell == parent
                    ) {
                        inner.delete(&key).await.unwrap();
                    }
                }
                let stray_seg = layout::segment(parent, 0, 99);
                inner
                    .put(&stray_seg, bytes::Bytes::from_static(&[1]), PutMode::Create)
                    .await
                    .unwrap();
                let ref_key = layout::reference(parent, origin.at, child);
                assert!(inner.0.keys().contains(&ref_key));

                if parent_first {
                    // Sweep 1: parent runs first -> it leaves its cell whole, reporting no loss
                    // (the unmarked fork ref still present, its deleted child holding nothing,
                    // board 19163); child still runs in the same sweep and retires the ref.
                    let p1 =
                        bucket_cell::collector::collect_cell(&*inner, parent, 81).await.unwrap();
                    assert_eq!(
                        (p1.skipped, p1.deleted, p1.retired),
                        (1, 0, 0),
                        "parent pass 1 before child retired ref: {p1:?}"
                    );
                    assert!(inner.0.keys().contains(&ref_key), "parent pass 1 kept {ref_key}");
                    assert!(inner.0.keys().contains(&stray_seg), "parent pass 1 kept {stray_seg}");
                    bucket_cell::collector::collect_cell(&*inner, child, 82).await.unwrap();
                    assert!(!inner.0.keys().contains(&ref_key), "child pass must retire {ref_key}");
                    // Sweep 2: parent heals and cleans the bucket.
                    bucket_cell::collector::collect_cell(&*inner, parent, 83).await.unwrap();
                } else {
                    // Sweep 1: child first retires ref, then parent succeeds immediately.
                    bucket_cell::collector::collect_cell(&*inner, child, 81).await.unwrap();
                    bucket_cell::collector::collect_cell(&*inner, parent, 82).await.unwrap();
                }
                assert!(
                    !inner.0.keys().contains(&stray_seg),
                    "parent leftover {stray_seg} was not collected (parent_first={parent_first})"
                );
                assert!(
                    bucket_cell::head::get(&*inner, parent).await.unwrap().is_none(),
                    "deleted parent head remained (parent_first={parent_first})"
                );
                assert!(
                    bucket_cell::head::get(&*inner, child).await.unwrap().is_none(),
                    "deleted child head remained (parent_first={parent_first})"
                );
                let left = testing::uncollected(&*inner).await;
                assert!(
                    left.is_empty(),
                    "bucket not clean after healing (parent_first={parent_first}): {left:?}"
                );
            }

            // (b) Orphan unmarked fork ref whose child has NO head at all over lost parent origin:
            // pass 1 must retire the orphan ref (zero data deleted) so pass 2 cleans the bucket.
            {
                let sim = SimBucket::new();
                let inner = Arc::new(Direct(sim));
                let parent = test_cell(1);
                let ghost_child = test_cell(9);
                let (_, origin) = image(&inner, parent, &[VERSION]).await;
                lifecycle::delete(&*inner, parent, 21, 2).await.unwrap();
                for key in inner.0.keys() {
                    if matches!(
                        layout::kind(&key),
                        layout::Kind::Checkpoint { cell, .. }
                            | layout::Kind::State { cell, .. }
                            | layout::Kind::Segment { cell, .. }
                            if cell == parent
                    ) {
                        inner.delete(&key).await.unwrap();
                    }
                }
                let stray_seg = layout::segment(parent, 0, 99);
                inner
                    .put(&stray_seg, bytes::Bytes::from_static(&[1]), PutMode::Create)
                    .await
                    .unwrap();
                let orphan_ref = layout::reference(parent, origin.at, ghost_child);
                let bytes = layout::encode(&layout::Reference::of(1));
                inner.put(&orphan_ref, bytes::Bytes::from(bytes), PutMode::Create).await.unwrap();

                let p1 = bucket_cell::collector::collect_cell(&*inner, parent, 81).await.expect(
                    "pass 1 should retire headless orphan fork ref instead of looping in Lost",
                );
                assert_eq!(p1.retired, 1);
                assert_eq!(p1.deleted, 0);
                assert!(inner.0.keys().contains(&stray_seg), "pass 1 must not delete data");
                assert!(!inner.0.keys().contains(&orphan_ref), "pass 1 must retire {orphan_ref}");

                bucket_cell::collector::collect_cell(&*inner, parent, 82).await.unwrap();
                assert!(!inner.0.keys().contains(&stray_seg), "pass 2 must reclaim {stray_seg}");
                assert!(bucket_cell::head::get(&*inner, parent).await.unwrap().is_none());
                let left = testing::uncollected(&*inner).await;
                assert!(left.is_empty(), "bucket not clean after orphan ref healing: {left:?}");
            }
        });
    }

    // Point 3: an unrecognized entry directly under `<C>refs/` (e.g. from a newer build) must
    // cause the collector to skip deleting anything from that cell cleanly without falsely
    // reporting `Error::Lost` (data gone) and without caching a stale skip digest.
    #[test]
    fn unrecognized_direct_ref_skips_deletes_without_reporting_lost() {
        block_on(async {
            let sim = SimBucket::new();
            let inner = Arc::new(Direct(sim));
            let cell = test_cell(1);
            let (writer, origin) = image(&inner, cell, &[VERSION]).await;
            writer.drop_versions(&BTreeSet::from([VERSION])).await.unwrap();
            // Add a newer segment + state so the dropped version's checkpoint would be reclaimable.
            let _ = testing::versioned_by(&writer, Vec::new(), VERSION + 1).await;
            writer.state_now().await.unwrap();
            let old_checkpoint = inner
                .0
                .keys()
                .into_iter()
                .find(|key| {
                    matches!(layout::kind(key), layout::Kind::Checkpoint { segment, .. }
                        if segment == origin.at)
                })
                .unwrap();
            let direct_unknown = format!("{}future-keeper", layout::references(cell));
            inner.put(&direct_unknown, bytes::Bytes::new(), PutMode::Create).await.unwrap();

            // collect_cell skips cleanly (not Error::Lost) and deletes nothing.
            let report = bucket_cell::collector::collect_cell(&*inner, cell, 81)
                .await
                .expect("unrecognized direct ref under refs/ must skip cleanly, not Error::Lost");
            assert_eq!(report.skipped, 1);
            assert_eq!(report.deleted, 0);
            assert!(inner.0.keys().contains(&old_checkpoint), "must keep {old_checkpoint}");

            // dry_run_cell also skips cleanly with zero candidates (not Error::Lost).
            let dry = Collector::new()
                .dry_run_cell(&*inner, cell)
                .await
                .expect("dry_run_cell must not report Error::Lost on unrecognized direct ref");
            assert!(dry.doomed.is_empty() && dry.retired.is_empty());

            // explain_cell refuses honestly without reporting Error::Lost.
            let explained = Collector::new().explain_cell(&*inner, cell, None).await;
            assert!(
                matches!(explained, Err(bucket_cell::Error::Read(_))),
                "explain_cell should fail with Error::Read (not Error::Lost), got {explained:?}"
            );

            // Once the unrecognized entry is removed, the next pass reclaims (digest was not
            // cached on the skipped pass).
            inner.delete(&direct_unknown).await.unwrap();
            let next = bucket_cell::collector::collect_cell(&*inner, cell, 82).await.unwrap();
            assert!(next.deleted > 0, "next pass must reclaim after unrecognized ref disappears");
            assert!(!inner.0.keys().contains(&old_checkpoint));
        });
    }
}
