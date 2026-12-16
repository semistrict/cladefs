// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! One shot per transition, inside the world's seeded scheduler. The controller sees
//! the actual key, can inspect the bucket and arm the next step before answering,
//! and can prove cancellation reached the pending request. No process-wide failpoints.

use futures::StreamExt as _;
use futures::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Step {
    PutLanded,
    Head,
    Delete,
}

#[derive(Debug)]
pub(super) enum Failure {
    Lost,
    Denied,
}

#[derive(Debug)]
pub(super) struct Hit {
    pub key: String,
    answer: oneshot::Sender<Option<Failure>>,
}

impl Hit {
    pub fn fail(self, how: Failure) {
        self.answer.send(Some(how)).expect("request ended before the fault");
    }

    pub fn resume(self) {
        self.answer.send(None).expect("request ended before resuming");
    }

    pub async fn cancelled(mut self) {
        madsim::time::timeout(Duration::from_secs(5), self.answer.closed())
            .await
            .expect("request survived its owner");
    }
}

struct Armed {
    step: Step,
    matches: Box<dyn Fn(&str) -> bool + Send>,
    hit: oneshot::Sender<Hit>,
}

#[derive(Clone, Default)]
pub(super) struct Cuts(Arc<Mutex<Option<Armed>>>);

impl Cuts {
    pub fn arm(
        &self,
        step: Step,
        matches: impl Fn(&str) -> bool + Send + 'static,
    ) -> impl Future<Output = Hit> {
        self.arm_within(step, matches, Duration::from_secs(30))
    }

    pub fn arm_within(
        &self,
        step: Step,
        matches: impl Fn(&str) -> bool + Send + 'static,
        within: Duration,
    ) -> impl Future<Output = Hit> {
        let (hit, seen) = oneshot::channel();
        let armed = Armed { step, matches: Box::new(matches), hit };
        assert!(self.0.lock().unwrap().replace(armed).is_none(), "previous cut never reached");
        async move {
            madsim::time::timeout(within, seen)
                .await
                .unwrap_or_else(|_| panic!("never reached {step:?}"))
                .unwrap()
        }
    }

    async fn at(&self, step: Step, path: &Path) -> object_store::Result<()> {
        let armed =
            self.0.lock().unwrap().take_if(|a| a.step == step && (a.matches)(path.as_ref()));
        let Some(armed) = armed else { return Ok(()) };
        let (answer, reply) = oneshot::channel();
        armed.hit.send(Hit { key: path.to_string(), answer }).unwrap();
        Err(match reply.await.expect("controller dropped a live request") {
            None => return Ok(()),
            Some(Failure::Lost) => object_store::Error::Generic {
                store: "interrupted",
                source: "503 Service Unavailable".into(),
            },
            Some(Failure::Denied) => object_store::Error::PermissionDenied {
                path: path.to_string(),
                source: "403 Forbidden".into(),
            },
        })
    }
}

#[derive(Default)]
struct Store {
    inner: object_store::memory::InMemory,
    cuts: Cuts,
}

pub(super) fn world() -> (Arc<crate::RoutedBucket>, Cuts) {
    let store = Arc::new(Store::default());
    let (bucket, _) =
        crate::seeded_bucket(store.clone(), bucket_cell::faults::Odds::NONE, Duration::ZERO);
    (bucket, store.cuts.clone())
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Interrupted")
    }
}

impl std::fmt::Display for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

#[async_trait::async_trait]
impl ObjectStore for Store {
    async fn put_opts(
        &self,
        path: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        let result = self.inner.put_opts(path, payload, opts).await?;
        self.cuts.at(Step::PutLanded, path).await?;
        Ok(result)
    }

    async fn get_opts(&self, path: &Path, opts: GetOptions) -> object_store::Result<GetResult> {
        if opts.head {
            self.cuts.at(Step::Head, path).await?;
        }
        self.inner.get_opts(path, opts).await
    }

    fn delete_stream(
        &self,
        paths: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let cuts = self.cuts.clone();
        self.inner.delete_stream(
            paths
                .then(move |item| {
                    let cuts = cuts.clone();
                    async move {
                        let path = item?;
                        cuts.at(Step::Delete, &path).await?;
                        Ok(path)
                    }
                })
                .boxed(),
        )
    }

    async fn put_multipart_opts(
        &self,
        path: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(path, opts).await
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        opts: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, opts).await
    }
}
