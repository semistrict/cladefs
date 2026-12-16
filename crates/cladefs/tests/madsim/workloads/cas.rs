// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Board 15910. A build's outputs have two durability boundaries. Only the
//! writer's disk can answer for a put before Flush. Only the bucket can answer
//! for a completed Flush once both peers and their disks are gone.

use crate::{
    Kept, STARTED_WITHIN, channel_with, hosts_keeping, kill_down, manager, peer, world_of_objects,
};
use bucket_cell::Bucket as _;
use bucket_cell::faults::Odds;
use bucket_cell::object_bucket::ObjectBucket;
use cladefs::cladefsd::cas::proto::{
    BatchGetBlobsRequest, BatchPutBlobsRequest, Digest, FlushRequest, GetActionResultRequest,
    PutActionResultRequest, PutBlobRequest, cas_client::CasClient,
};
use cladefs::cladefsd::cas::{fuzz_hooks::ActionResult, sha256};
use madsim::rand::Rng as _;
use object_store::memory::InMemory;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Client = CasClient<tonic::transport::Channel>;

async fn client(host: u8) -> Client {
    // Use the same bounded boot/restart wait as the cell workloads.
    CasClient::new(channel_with(host, STARTED_WITHIN, Duration::from_millis(100), "").await)
}

/// Each fork freezes the store before a later successful upload could
/// repair a dangling reference. Never wait on simulated I/O inside put.
#[derive(Debug)]
struct Publications {
    objects: Arc<InMemory>,
    rejected_pack: tokio::sync::Notify,
    snapshots: Mutex<Vec<InMemory>>,
}

impl bucket_cell::faults::PutObserver for Publications {
    fn put(&self, key: &str, landed: bool) {
        if landed && key.starts_with("_cas/ac/") {
            self.snapshots.lock().unwrap().push(self.objects.fork());
        } else if !landed && key.starts_with("_cas/packs/") {
            self.rejected_pack.notify_one();
        }
    }
}

struct Build {
    blobs: Vec<PutBlobRequest>,
    action: PutActionResultRequest,
}

impl Build {
    fn new() -> Self {
        let mut rng = madsim::rand::thread_rng();
        // Either side of the peer's inline limit, in one open pack.
        let sizes = [rng.gen_range(1..4096), rng.gen_range(65_537..131_072)];
        let blobs = sizes
            .into_iter()
            .map(|size| {
                let mut data = vec![0; size];
                rng.fill(&mut data[..]);
                let digest = Digest { sha256: sha256(&data).to_vec(), size: size as u64 };
                PutBlobRequest { digest: Some(digest), data, offset: 0 }
            })
            .collect::<Vec<_>>();
        let action = PutActionResultRequest {
            action: sha256(b"compile").to_vec(),
            result: b"build succeeded".to_vec(),
            outputs: blobs.iter().map(|b| b.digest.clone().unwrap()).collect(),
        };
        Self { blobs, action }
    }

    async fn put(&self, writer: &mut Client) {
        let put = BatchPutBlobsRequest { blobs: self.blobs.clone() };
        let statuses = writer.batch_put_blobs(put).await.unwrap().into_inner().statuses;
        assert_eq!(statuses.len(), self.blobs.len());
        for (status, blob) in statuses.iter().zip(&self.blobs) {
            assert_eq!(status.code, 0, "{status:?}");
            assert_eq!(status.digest, blob.digest);
        }
    }

    async fn read(&self, reader: &mut Client, hint_peer: String) {
        let get = BatchGetBlobsRequest { digests: self.action.outputs.clone(), hint_peer };
        let blobs = reader.batch_get_blobs(get).await.unwrap().into_inner().blobs;
        assert_eq!(blobs.len(), self.blobs.len());
        for (got, expected) in blobs.iter().zip(&self.blobs) {
            let status = got.status.as_ref().unwrap();
            assert_eq!(status.code, 0, "{status:?}");
            assert_eq!(status.digest, expected.digest);
            assert!(got.data == expected.data, "wrong bytes for {:?}", expected.digest);
        }
    }

    // Inspect the bucket behind the fault gate. A peer or an in-memory action
    // cache could otherwise hide a reference to an absent pack.
    async fn published(&self, raw: &ObjectBucket) {
        let actions = raw.list("_cas/ac/").await.unwrap();
        let [action] = actions.as_slice() else { panic!("expected one action, got {actions:?}") };
        let object = raw.get(&action.key).await.unwrap();
        let result = ActionResult::decode(&object.bytes, "_cas/packs/").unwrap();
        assert_eq!(result.result, self.action.result);
        assert_eq!(result.outputs.len(), self.blobs.len());
        for (output, blob) in result.outputs.iter().zip(&self.blobs) {
            let digest = blob.digest.as_ref().unwrap();
            assert_eq!(output.sha.as_slice(), digest.sha256);
            assert_eq!(output.size, digest.size);
            let (pack, stored) = output.at.as_ref().expect("published output has no location");
            let bytes = raw.get(pack).await.expect("published output has no pack").bytes;
            let end = stored.offset.checked_add(stored.len).unwrap();
            let range = usize::try_from(stored.offset).unwrap()..usize::try_from(end).unwrap();
            let unpacked =
                stored.unpack(&output.sha, bytes.get(range).expect("output outside pack")).unwrap();
            assert!(unpacked == blob.data, "wrong bytes at published location");
        }
    }
}

#[madsim::test]
async fn acknowledged_blobs_survive_restart_and_flushed_actions_survive_disk_loss() {
    let (bucket, gate, objects) = world_of_objects();
    gate.set(Odds::NONE);
    let raw = ObjectBucket::new(objects.clone(), "");
    let (nodes, _) = hosts_keeping(2, &bucket, Kept { cas: true, ..Kept::peers(2) });
    let [one, two] = [nodes[0].id(), nodes[1].id()];
    manager()
        .spawn(async move {
            let build = Build::new();
            let mut writer = client(1).await;
            let mut reader = client(2).await;
            build.put(&mut writer).await;
            build.read(&mut reader, peer(1).to_string()).await;
            assert!(raw.list("_cas/packs/").await.unwrap().is_empty());

            // The disk must suffice even if a peer has just cached every output.
            drop(writer);
            let net = madsim::net::NetSim::current();
            net.clog_link(one, two);
            net.clog_link(two, one);
            crate::restart_host(one).await;
            let mut writer = client(1).await;
            build.read(&mut writer, String::new()).await;
            net.unclog_link(one, two);
            net.unclog_link(two, one);

            // Recovery may already be uploading the first pack. Give this action
            // fresh outputs whose pack cannot possibly have landed yet.
            writer.flush(FlushRequest {}).await.unwrap();
            let publications = Arc::new(Publications {
                objects,
                rejected_pack: tokio::sync::Notify::new(),
                snapshots: Mutex::new(Vec::new()),
            });
            gate.observe_puts(publications.clone());
            let next = Build::new();
            next.put(&mut writer).await;
            writer.put_action_result(next.action.clone()).await.unwrap();
            gate.set(Odds { fail_before: 1.0, ..Odds::NONE });
            let flush = writer.flush(FlushRequest {});
            tokio::pin!(flush);
            tokio::select! {
                biased;
                result = &mut flush => panic!("Flush answered before pack refusal: {result:?}"),
                result = madsim::time::timeout(Duration::from_secs(30), publications.rejected_pack.notified()) =>
                    result.expect("no pack upload reached the failed bucket"),
            }
            let outage = Duration::from_millis(madsim::rand::thread_rng().gen_range(250..1500));
            assert!(
                madsim::time::timeout(outage, &mut flush).await.is_err(),
                "Flush answered with the bucket unreachable"
            );
            assert!(raw.list("_cas/ac/").await.unwrap().is_empty());
            gate.set(Odds::NONE);
            madsim::time::timeout(Duration::from_secs(90), flush)
                .await
                .expect("Flush stuck after healing")
                .unwrap();
            let snapshots = std::mem::take(&mut *publications.snapshots.lock().unwrap());
            assert!(!snapshots.is_empty(), "no action publication observed");
            for snapshot in snapshots {
                next.published(&ObjectBucket::new(Arc::new(snapshot), "")).await;
            }
            next.published(&raw).await;

            // No live peer or disk can answer the next reads.
            drop(reader);
            for node in [one, two] {
                kill_down(node).await;
                host_fs::lose(node);
            }
            node_local::start(one);
            let mut cold = client(1).await;
            let get = GetActionResultRequest { action: next.action.action.clone() };
            let action = cold.get_action_result(get).await.unwrap().into_inner();
            assert_eq!(action.result, next.action.result);
            assert_eq!(action.outputs, next.action.outputs);
            next.read(&mut cold, String::new()).await;
            build.read(&mut cold, String::new()).await;
        })
        .await
        .unwrap();
}
