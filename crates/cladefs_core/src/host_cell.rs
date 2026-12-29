// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Cells in the host's directories, as both of cladefs's host stacks keep them: the images
//! [`Storage`](crate::Storage) mounts, and the cells [`OpenCell`](crate::OpenCell) serves a
//! guest. Either makes, opens, forks and deletes its cells here, so that both do it alike. Neither
//! collects them: what their segments hold that no extent is in leaves with the segments, once
//! acknowledged in the bucket, whose collector takes it back (TASK-165.8).
//!
//! Every cell directory keeps its cell in a bucket, which its description names (TASK-165.6): one
//! made on a host of cladefs's system, this host's (`[bucket].url`); one made elsewhere, as an
//! image of the cladefs CLI's or a test's is, a file bucket of its own, beside its directory, which
//! its forks share ([`create`]). Opening a cell directory opens its bucket ([`Opened`]), the one
//! this process has of that URL ([`bucket`]). A cell directory made by older code, of an older
//! format, is refused (`local_cell::Format`), opened or deleted alike: nothing reads or converts
//! it.
//!
//! A cell directory holds its cell alone. Forks, versions and deletions are the bucket's
//! (TASK-165.7): a fork is a commit of its parent's naming the child, made once its segment is
//! acknowledged, which gives the child its record; the child's directory is made only then, a
//! cell directory of its own taking the child's state from the bucket ([`fork`]).

use crate::copies;
use crate::error::{Errno, Error};
use crate::faults::failpoint;
use anyhow::Context as _;
use bucket_cell::Bucket as _;
use bucket_cell::cell;
use bucket_cell::layout::{CellId, Child};
use bucket_cell::lifecycle::OnHost;
use bucket_cell::object_bucket::ObjectBucket;
use local_cell::upload::{self, Failure, Uploader};
use local_cell::{Description, HostDir, LocalCell, Making, Options, Recovering};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The size of the blocks cells' extents are read and written in. Their capacities are multiples
/// of it.
pub const BLOCK_SIZE: u32 = 4096;

/// The default tenant (TASK-364), of the cells made for no tenant of the host's: the cladefs
/// CLI's images, an ungranted caller's cells, public bases, tests'. Its cells with writers alone
/// fork into other tenants' cells ([`may_fork_into`], TASK-395.9).
pub const DEFAULT_TENANT: u64 = bucket_cell::layout::DEFAULT_TENANT;

/// cladefs: whether a fork of `parent` by `uploader`, its uploader, may make a new cell of
/// `tenant`'s (TASK-395.9): `EACCES` if `parent` has a writer and `cell` is another tenant's than
/// its own, unless its own is the default tenant's ([`DEFAULT_TENANT`]), as the daemon's own cells
/// and public bases are. Inheritance across tenants is the default tenant's and shared versions'
/// alone: a fork of a version is checked at the read of the head naming the version its child's
/// making makes instead (`lifecycle::finish_point_fork`, TASK-395.7).
pub fn may_fork_into(
    parent: CellId,
    uploader: &Uploader<HostDir>,
    tenant: u64,
) -> Result<(), Error> {
    let own = parent.tenant;
    if uploader.is_at_version() || own == DEFAULT_TENANT || own == tenant {
        return Ok(());
    }
    let refused = format!(
        "forking cell {parent} to a cell of tenant {tenant}: a cell with a writer forks to \
         another tenant's cell only from the default tenant's"
    );
    Err(Error::new(anyhow::Error::new(Errno::EACCES).context(refused)))
}

/// The cell of a new cell of `tenant`'s, of `bucket`: the cell's ID and its cell's one no
/// other cell of the bucket has, nor will (`bucket_cell::objectid`), so that cells made apart,
/// and the forks of one, mint extent IDs of their own (backlog doc-4), which a host's cache of
/// extents keys them by (TASK-364). A cell's ID is its cell's: no caller names a new one.
pub async fn new_cell(bucket: &ObjectBucket, tenant: u64) -> Result<CellId, Failure> {
    let id = bucket.new_objectid().await?;
    Ok(CellId { tenant, id })
}

/// A new cell of `tenant`'s, of the bucket at `url` on `host`, as [`new_cell`] gives it.
#[cfg(all(target_os = "linux", not(madsim)))]
pub async fn new_cell_at_on(host: &crate::Host, url: &str, tenant: u64) -> Result<CellId, Failure> {
    new_cell(&*bucket_loaded_on(host, url).await?, tenant).await
}

/// A cell of a new cell of the default tenant's, of a random ID no allocator gave: for tests
/// that write a cell's objects themselves, as no cell does, or name a fork's child
/// (`OpenCell::fork_to`).
#[cfg(any(test, feature = "testing"))]
pub fn new_alone() -> CellId {
    named(DEFAULT_TENANT)
}

/// A new cell of `tenant`'s, of a random ID no allocator gives (`bucket_cell::objectid::named`).
#[cfg(any(test, feature = "testing"))]
pub fn named(tenant: u64) -> CellId {
    CellId { tenant, id: bucket_cell::objectid::named() }
}

/// A child of a fork of `parent`, of a random ID no allocator gave, for tests that name it
/// (`OpenCell::fork_to`): of a new cell of its tenant's. Random, not next to its parent's: an
/// allocator gives the IDs of its block in order, the next to another cell.
#[cfg(any(test, feature = "testing"))]
pub fn fork_child(parent: CellId) -> CellId {
    named(parent.tenant)
}

/// The cell a new cell directory is made of (TASK-364).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellOf {
    /// A new cell of the tenant's, its ID its bucket's to give ([`new_cell`]).
    New(u64),
    /// A cell the bucket has (`ENOENT` otherwise), which the cell directory takes as it opens, or
    /// reads, if a version.
    Taken(CellId),
    /// The cell of an ID given, made unless the bucket has it: a new one, its ID the bucket's
    /// already ([`new_cell_at_on`]), as the FUSE mount's are, or one a test chose, no allocator's, for
    /// tests that write extents of a cell they name, or take it again.
    Named(CellId),
    /// cladefs: a new cell, its ID its bucket's allocator gave it just now ([`new_cell`]), so that
    /// no head of it is anywhere: made as [`CellOf::New`] makes one, with no read of its head
    /// (board 16305), as a daemon makes a cell in its canonical directory, named before it is made.
    Minted(CellId),
}

/// What the name of the directory beside a cell's that is its own file bucket ends with, where no
/// host's bucket is ([`create`]): beside it, not in it, as its forks keep their cells there,
/// which outlive it.
const OWN_BUCKET: &str = ".bucket";

/// The fencing token a copy of a cell never placed takes its cell with where no placement names
/// one, as for the cladefs CLI's images ([`token`]): the first placement's.
const FIRST_PLACEMENT: u64 = 1;

/// Explicit per-host bucket registry and versions-made map (board 10962), replacing `BUCKETS` and
/// `VERSIONS_MADE` `node_local!` statics.
pub struct State {
    /// The buckets this host keeps cells in, by their URLs: one each, which every cell naming it
    /// shares.
    buckets: Mutex<BTreeMap<String, Arc<ObjectBucket>>>,
    /// Home bucket URL configured on this host (from TOML `[bucket].url`, board 15645).
    home_bucket: Mutex<Option<String>>,
    /// Shared filtered bucket-option snapshot reused by every bucket opened on this host
    /// (board 9684).
    options: std::sync::OnceLock<Arc<bucket_cell::object_bucket::BucketOptions>>,
    /// cladefs: the cells this host made versions of, by the version (cell and ID).
    versions_made: Mutex<BTreeMap<(CellId, u64), PathBuf>>,
    /// cladefs: the storage version the host's home bucket is at (doc-28), which `local_cell`'s
    /// host shares.
    ratchet: Arc<formats::Ratchet>,
    /// cladefs: the host's stop, which every bucket it keeps hears (board 18482).
    stopping: bucket_cell::bucket::Stopping,
}

impl State {
    /// Wires `bucket` to hear this host's stop (board 18482).
    pub fn with_host_stopping(&self, bucket: ObjectBucket) -> ObjectBucket {
        bucket.with_stopping(self.stopping.clone())
    }

    /// Returns a per-host isolated [`ObjectBucket`] handle over `bucket`'s underlying store,
    /// bound to this host's own ratchet and [`Stopping`] signal (board 19236).
    pub fn isolate_bucket(&self, bucket: &ObjectBucket) -> ObjectBucket {
        bucket.isolated_for_host(self.ratchet.clone(), self.stopping.clone())
    }

    pub fn new(ratchet: Arc<formats::Ratchet>) -> Self {
        Self {
            buckets: Mutex::new(BTreeMap::new()),
            home_bucket: Mutex::new(None),
            options: std::sync::OnceLock::new(),
            versions_made: Mutex::new(BTreeMap::new()),
            ratchet,
            stopping: bucket_cell::bucket::Stopping::default(),
        }
    }

    pub(crate) fn set_home_bucket(&self, url: String) {
        *self.home_bucket.lock().unwrap() = Some(url);
    }

    pub(crate) fn home_bucket(&self) -> Option<String> {
        self.home_bucket.lock().unwrap().clone()
    }

    pub(crate) fn set_bucket_options(
        &self,
        options: Arc<bucket_cell::object_bucket::BucketOptions>,
    ) {
        // Once initialized, keep the first options snapshot.
        let _ = self.options.set(options);
    }

    fn bucket_options(&self) -> Arc<bucket_cell::object_bucket::BucketOptions> {
        self.options
            .get_or_init(|| Arc::new(bucket_cell::object_bucket::BucketOptions::from_env()))
            .clone()
    }
}

/// cladefs: tells every bucket `host` keeps, and every one it opens from now on, that `host` stops,
/// as its daemon drains (board 18482): what waits on another host's progress through them, as a
/// fork's read of a parent another host is taking, gives up from then on, rather than holding the
/// drain ([`bucket_cell::Bucket::stopping`]).
pub fn stop_buckets_on(host: &crate::Host) {
    host.host_cells().stopping.stop();
}

/// The bucket at `url` in `state`: `state`'s cached handle, opened without a network probe if none
/// is cached yet.
pub fn bucket_in(state: &State, url: &str) -> anyhow::Result<Arc<ObjectBucket>> {
    bucket_in_with_runtime(state, url, None)
}

fn bucket_in_with_runtime(
    state: &State,
    url: &str,
    http_runtime: Option<bucket_cell::client::HttpRuntime>,
) -> anyhow::Result<Arc<ObjectBucket>> {
    if let Some(bucket) = state.buckets.lock().unwrap().get(url) {
        return Ok(bucket.clone());
    }
    let options = state.bucket_options();
    let mut bucket = match http_runtime {
        Some(runtime) => options.open_url_on(url, runtime).map_err(anyhow::Error::msg)?,
        None => options.open_url(url).map_err(anyhow::Error::msg)?,
    };
    if state.home_bucket().or_else(host_bucket_url).as_deref() == Some(url) {
        bucket = bucket.with_ratchet(state.ratchet.clone());
    }
    let bucket = Arc::new(state.with_host_stopping(bucket));
    let mut guard = state.buckets.lock().unwrap();
    Ok(guard.entry(url.to_owned()).or_insert(bucket).clone())
}

/// The bucket at `url` on `host` ([`ObjectBucket::from_url`]): `host`'s, made if it has none yet.
/// Cloud HTTP buckets drive their pooled connections on `host`'s shared `cladefs bucket` runtime
/// so no connection driver task can ever be stranded on a caller's parked or transient runtime.
pub fn bucket_on(host: &crate::Host, url: &str) -> anyhow::Result<Arc<ObjectBucket>> {
    let state = host.host_cells();
    if let Some(bucket) = state.buckets.lock().unwrap().get(url) {
        return Ok(bucket.clone());
    }
    let http_runtime = match bucket_cell::object_bucket::provider_of(url) {
        Ok("s3" | "gcs" | "azure") => {
            Some(local_cell::upload::bucket_http_runtime_on(host.local())?)
        }
        // Local/in-memory or malformed URLs need no HTTP runtime; `open_url` reports invalid URLs.
        Ok(_) | Err(_) => None,
    };
    bucket_in_with_runtime(state, url, http_runtime)
}

/// [`bucket_on`], the storage version the bucket is at (doc-28) read if it wasn't yet, by requests
/// made once each (board 15226): for what opens a cell of it, or makes one.
pub async fn bucket_loaded_on(host: &crate::Host, url: &str) -> anyhow::Result<Arc<ObjectBucket>> {
    let bucket = bucket_on(host, url)?;
    if bucket.ratchet().read().is_none() {
        bucket_cell::gates::load_once(&*bucket)
            .await
            .with_context(|| format!("the storage version of the bucket {url}"))?;
    }
    Ok(bucket)
}

/// [`bucket_loaded_on`], for what makes a cell of it: formatted first if it is empty, as a bucket
/// holding a cell but no metadata is one no host opens (board 16149).
async fn bucket_formatted_on(host: &crate::Host, url: &str) -> anyhow::Result<Arc<ObjectBucket>> {
    let bucket = bucket_loaded_on(host, url).await?;
    if bucket.ratchet().read().is_none() {
        bucket_cell::gates::ensure_formatted(&*bucket)
            .await
            .with_context(|| format!("formatting the bucket {url}"))?;
    }
    Ok(bucket)
}

/// The buckets `host` keeps cells in, by their URLs.
pub fn buckets_on(host: &crate::Host) -> Vec<(String, Arc<ObjectBucket>)> {
    let guard = host.host_cells().buckets.lock().unwrap();
    guard.iter().map(|(url, bucket)| (url.clone(), bucket.clone())).collect()
}

/// The bucket at `url` ([`ObjectBucket::from_url`]): this process's, made if it has none yet.
#[cfg(not(madsim))]
pub fn bucket(url: &str) -> anyhow::Result<Arc<ObjectBucket>> {
    bucket_on(crate::Host::process(), url)
}

/// cladefs: the URLs of the buckets `host` opened, for tests counting them (board 8443).
#[cfg(any(test, feature = "testing"))]
pub fn buckets_opened_on(host: &crate::Host) -> Vec<String> {
    host.host_cells().buckets.lock().unwrap().keys().cloned().collect()
}

/// cladefs: what the decoded states of the cells `host`'s buckets keep hold.
pub fn decoded_held_on(host: &crate::Host) -> bucket_cell::recovery::Held {
    let guard = host.host_cells().buckets.lock().unwrap();
    (guard.values())
        .filter_map(|bucket| bucket_cell::Bucket::decoded(&**bucket))
        .map(bucket_cell::recovery::Decoded::held)
        .fold(bucket_cell::recovery::Held::default(), std::ops::Add::add)
}

/// cladefs: estimated bytes of idle decoded states retained strongly across `host`'s buckets
/// (board 11554).
pub fn decoded_kept_bytes_on(host: &crate::Host) -> u64 {
    let guard = host.host_cells().buckets.lock().unwrap();
    (guard.values())
        .filter_map(|bucket| bucket_cell::Bucket::decoded(&**bucket))
        .map(bucket_cell::recovery::Decoded::kept_bytes)
        .sum()
}

/// cladefs: evicts strong idle decoded states across `host`'s buckets until at most `target` bytes
/// remain, returning the total bytes evicted (board 11554).
pub fn evict_decoded_on(host: &crate::Host, target: u64) -> u64 {
    let buckets: Vec<Arc<ObjectBucket>> =
        host.host_cells().buckets.lock().unwrap().values().cloned().collect();
    let mut left = target;
    let mut evicted = 0;
    for bucket in buckets {
        let Some(decoded) = bucket_cell::Bucket::decoded(&*bucket) else { continue };
        let kept = decoded.kept_bytes();
        if kept > left {
            evicted += decoded.evict_to(left);
        }
        left = left.saturating_sub(decoded.kept_bytes());
    }
    evicted
}

/// Makes `bucket` `host`'s of `url`, before any cell naming it opens.
#[cfg(any(test, feature = "testing", madsim))]
pub fn use_bucket_on(host: &crate::Host, url: &str, bucket: Arc<ObjectBucket>) {
    let mut guard = host.host_cells().buckets.lock().unwrap();
    let had = guard.entry(url.to_owned()).or_insert_with(|| bucket.clone());
    assert!(Arc::ptr_eq(had, &bucket), "this host has another bucket at {url}");
}

/// Makes `bucket` this process's of `url`, before any cell naming it opens, as the tests do the
/// buckets they put themselves in front of, and the simulation the bucket its hosts share; unless
/// it is already, the same.
#[cfg(all(test, not(madsim)))]
pub fn use_bucket(url: &str, bucket: Arc<ObjectBucket>) {
    use_bucket_on(crate::Host::process(), url, bucket);
}

/// cladefs: the URL of `host`'s home bucket: what [`crate::Host::configure`] set (from TOML
/// `[bucket].url`), else [`host_bucket_url`] (including the process host outside madsim, board 17751).
pub fn host_bucket_url_on(host: &crate::Host) -> Option<String> {
    if let Some(url) = host.home_bucket_url() {
        return Some(url);
    }
    host_bucket_url()
}

/// cladefs: the URL of this host's bucket, if it is a host of cladefs's system: what a test made
/// it ([`use_host_bucket`]), then the process host's home bucket outside madsim, then
/// `CLADEFSD_BUCKET`.
pub fn host_bucket_url() -> Option<String> {
    #[cfg(test)]
    if let Some(url) = HOST_BUCKET.lock().unwrap().clone() {
        return Some(url);
    }
    #[cfg(not(madsim))]
    if let Some(url) = crate::Host::process().home_bucket_url() {
        return Some(url);
    }
    env_bucket_url()
}

fn env_bucket_url() -> Option<String> {
    // Unset, or not UTF-8, which no URL is: none.
    node_local::env::var("CLADEFSD_BUCKET").ok().filter(|url| !url.is_empty())
}

/// cladefs: the host's bucket's URL as a test made it ([`use_host_bucket`]).
#[cfg(test)]
static HOST_BUCKET: Mutex<Option<String>> = Mutex::new(None);

/// cladefs: makes `url` this host's bucket's, before `CLADEFSD_BUCKET`: as a test whose threads
/// may read the environment already makes it, where setting the variable would race their reads
/// (`std::env::set_var`'s safety, TASK-444.16).
#[cfg(test)]
pub fn use_host_bucket(url: String) {
    *HOST_BUCKET.lock().unwrap() = Some(url);
}

/// The URL of the bucket a cell made at `path` on `host` keeps its cells in: `host`'s home
/// bucket if configured, else a file bucket of the cell's own.
pub fn bucket_for_on(host: &crate::Host, path: &Path) -> anyhow::Result<String> {
    bucket_named(host_bucket_url_on(host), path)
}

/// The URL of the bucket a cell made at `path`, a directory, keeps its cells in: this host's,
/// if it is a host of cladefs's system ([`host_bucket_url`], as [`crate::bucket::Host`] has
/// it); else a file bucket of the cell's own ([`bucket_named`]).
pub fn bucket_for(path: &Path) -> anyhow::Result<String> {
    bucket_named(host_bucket_url(), path)
}

/// The URL of the bucket a cell made at `path`, a directory, keeps its cell in, on the host
/// whose bucket's URL is `host`, if it is one: that; or a file bucket of the cell's own, beside
/// its directory ([`OWN_BUCKET`]), which its forks share, and which outlives it.
fn bucket_named(host: Option<String>, path: &Path) -> anyhow::Result<String> {
    if let Some(url) = host {
        return Ok(url);
    }
    let path = upload::blocking(|| -> std::io::Result<PathBuf> {
        // sync host_fs: synchronous `bucket_for` path canonicalization for non-host-bucket cells.
        match host_fs::canonicalize(path) {
            Ok(path) => Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match (path.parent(), path.file_name()) {
                    (Some(parent), Some(name)) => {
                        let parent =
                            if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
                        // sync host_fs: synchronous `bucket_for` parent canonicalization.
                        Ok(host_fs::canonicalize(parent)?.join(name))
                    }
                    _ => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    })?;
    let name = path.file_name().ok_or_else(|| anyhow::anyhow!("{} has no name", path.display()))?;
    let own = path.with_file_name(format!("{}{OWN_BUCKET}", name.to_string_lossy()));
    let url = url::Url::from_directory_path(&own)
        .map_err(|()| anyhow::anyhow!("{} names no file bucket", own.display()))?;
    Ok(url.to_string())
}

/// Whether `local` keeps its cell in a file bucket no host's collector collects: one made beside
/// a cell directory, where no host's bucket was ([`bucket_named`]), its own or that of the
/// cell it was forked from, which its forks share.
pub fn keeps_own_bucket(local: &LocalCell<HostDir>) -> bool {
    let url = local.bucket().unwrap_or_default();
    url.starts_with("file:") && url.trim_end_matches('/').ends_with(OWN_BUCKET)
}

/// The fencing token configured on `host`, else [`token`] (board 17751).
pub fn token_on(host: &crate::Host) -> Result<u64, Failure> {
    if let Some(token) = host.configured_token() {
        return Ok(token);
    }
    token()
}

/// The fencing token copies of cells never placed take their cells with where this process
/// opens them as no host's daemon does, as [`crate::Storage`] does: this host's placement's, if it
/// is a host of cladefs's system (`CLADEFSD_TOKEN`, [`crate::bucket::host_token`]); else the
/// first placement's. So the daemon and the cladefs CLI on one host take each other's cells.
pub fn token() -> Result<u64, Failure> {
    #[cfg(not(madsim))]
    if let Some(token) = crate::bucket::process_token() {
        return Ok(token);
    }
    match node_local::env::var_os("CLADEFSD_TOKEN").filter(|token| !token.is_empty()) {
        Some(_) => crate::bucket::host_token(),
        None => Ok(FIRST_PLACEMENT),
    }
}

/// How a cell `host` opens where no host's daemon serves it keeps its cell in its bucket.
pub fn keeping_on(host: &crate::Host) -> Result<upload::Options, Failure> {
    let fetching = Some(crate::bucket::fetching_on(host));
    Ok(upload::Options { token: token_on(host)?, fetching, ..Default::default() })
}

/// How a cell this process opens where no host's daemon serves it keeps its cell in its bucket:
/// its uploader's options, as a copy never placed takes its cell's head here ([`token`]).
#[cfg(all(any(test, feature = "testing"), not(madsim)))]
pub fn keeping() -> Result<upload::Options, Failure> {
    keeping_on(crate::Host::process())
}

/// A cell directory opened ([`open`]), with the bucket its description names, which its cell is
/// kept in, and its uploader, which took the cell's head, or holds its version (TASK-165.9).
pub struct Opened {
    pub local: Arc<LocalCell<HostDir>>,
    pub bucket: Arc<ObjectBucket>,
    pub uploader: Uploader<HostDir>,
    /// True only when this creation won the conditional bucket head creation (`keys::make`
    /// returned `true`), so failure cleanup knows whether `path` owns the bucket head without
    /// re-reading `unmade` from disk (board 15718, review 437 #2761/#2762).
    pub owned_bucket_child: bool,
    /// `(dev, ino)` of the directory created by this maker, used to bind failure cleanup so a
    /// concurrent replacement at `path` is never removed or marked unmade (review 439 #2794).
    pub created_dir_inode: Option<(u64, u64)>,
    /// The random writer `holder` ID used when taking the bucket head, so owned failure retirement
    /// only retires a head still owned by this creator (review 439 #2793).
    pub holder: u64,
    /// The fencing token used when opening/taking this cell.
    pub token: u64,
}

impl Opened {
    /// The cell, whose maker made it whole (TASK-196): opening it opens it from now on.
    pub fn made(&self) -> anyhow::Result<()> {
        self.local.made()
    }

    /// cladefs: places this already-open cell at `token` through its held directory lock
    /// (review 869 finding 5100).
    pub fn place(&self, host: &crate::Host, token: u64) -> anyhow::Result<()> {
        local_cell::place_open_cell(host.local(), &self.local, token, false)?;
        Ok(())
    }

    /// cladefs: closes it, its uploader stopped (`Uploader::close`), and returns once nothing of it
    /// holds the cell open, which may be opened again at once (TASK-685.3).
    pub async fn close(self) {
        let Opened { local, bucket, uploader, .. } = self;
        // Mark closing before any `.await` so concurrent openers wait, stop the uploader while
        // `local` is still open so final uploads finish, then close `local` asynchronously so
        // `LocalCell::drop` never blocks an async worker thread.
        local.closing();
        uploader.close().await;
        // Its maker, answered already, isn't told: its host remembers what it lost.
        if let Err(err) = local.close_without().await {
            log::error!("cladefs: closing an extent store: {err:#}");
        }
        drop((local, bucket));
    }

    /// cladefs: its close ([`Opened::close`]), the cell marked closing now, so that an opening of
    /// it after waits for it: for a caller that lets it close behind, as a cell made here closes
    /// once its head is created (board 16305).
    pub fn closing(self) -> futures::future::BoxFuture<'static, ()> {
        use futures::FutureExt as _;
        self.local.closing();
        self.close().boxed()
    }
}

/// The bucket the cell directory at `path` names on `host`, if its description is there.
pub fn bucket_at_on(host: &crate::Host, path: &Path) -> anyhow::Result<Option<Arc<ObjectBucket>>> {
    match local_cell::host_bucket(path) {
        Ok(Some(url)) => Ok(Some(bucket_on(host, &url)?)),
        Ok(None) => Ok(None),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// Async version of [`bucket_at_on`] that offloads directory metadata reads (including
/// `store.deleted` fallback) to `host_fs::blocking_async`.
pub async fn bucket_at_async_on(
    host: &crate::Host,
    path: &Path,
) -> anyhow::Result<Option<Arc<ObjectBucket>>> {
    let path = path.to_owned();
    let url = host_fs::blocking_async(move || match local_cell::host_bucket(&path) {
        Ok(url) => Ok(url),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
        {
            // When `store` was already renamed to `store.deleted` (board 16430 / interrupted
            // deletion), fall back to the bucket URL recorded in `store.deleted` so deletion
            // resume resolves the cell's bucket even without a default daemon bucket.
            match local_cell::host_deleted_bucket_cell(&path) {
                Ok(Some((_, _, _, url))) => Ok(url),
                Ok(None) => Ok(None),
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    })
    .await?;
    match url {
        Some(url) => Ok(Some(bucket_loaded_on(host, &url).await?)),
        None => Ok(None),
    }
}

/// The options cells are opened with: their extents hold at most what the guest's device says
/// one does (doc-4's `max_extent`).
pub fn options() -> Options {
    Options { max_extent: crate::OpenCell::MAX_EXTENT, ..Options::default() }
}

/// Makes a new cell at `path` on `host`, whole, as made.
pub async fn create_on(
    host: &crate::Host,
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    keeping: upload::Options,
) -> Result<Opened, Failure> {
    let opened = create_unmade_on(host, path, capacity, of, kind, None, keeping).await?;
    let expected_cell = opened.local.description().cell;
    let expected_inode = opened.created_dir_inode;
    let bucket = Arc::clone(&opened.bucket);
    let owned_head = opened
        .owned_bucket_child
        .then_some(bucket_cell::lifecycle::UnmadeHead::OwnedBy { holder: opened.holder });
    let token = opened.token;
    if let Err(err) = host_fs::blocking_async(|| opened.made()).await {
        opened.close().await;
        // Its making's last step failing may have left it looking made (`UNMADE` gone, not
        // durably): retire any owned head before discarding the local directory, and bind cleanup
        // to `(expected_inode, expected_cell)` so a concurrent replacement at `path` is never
        // removed or marked unmade (board 5668, review 437 #2762, review 439 #2793/#2794/#2797).
        retire_and_discard_created_on(
            host,
            path,
            Some(&bucket),
            Some(expected_cell),
            token,
            expected_inode,
            owned_head,
        )
        .await;
        return Err(err.into());
    }
    Ok(opened)
}

#[cfg(all(test, not(madsim)))]
pub async fn create(
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    keeping: upload::Options,
) -> Result<Opened, Failure> {
    create_on(crate::Host::process(), path, capacity, of, kind, keeping).await
}

/// Makes a new cell at `path` on `host`, unmade until its maker says it is whole.
pub async fn create_unmade_on(
    host: &crate::Host,
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    bucket: Option<&str>,
    keeping: upload::Options,
) -> Result<Opened, Failure> {
    create_unmade_with_kind_on(host, path, capacity, of, Some(kind), bucket, keeping).await
}

/// Like [`create_unmade_on`], but when `of` is [`CellOf::Taken`] and `expected_kind` is `None`,
/// recovers the cell's stored kind from its bucket head rather than requiring the caller to know
/// it up front (hotbed review 292 finding 1703).
pub async fn create_unmade_with_kind_on(
    host: &crate::Host,
    path: &Path,
    capacity: u64,
    of: CellOf,
    expected_kind: Option<cell::Kind>,
    bucket: Option<&str>,
    keeping: upload::Options,
) -> Result<Opened, Failure> {
    let keeping = in_copy_at(path, keeping);
    let mut created_dir = false;
    let mut created_dir_inode: Option<(u64, u64)> = None;
    let mut created_bucket: Option<Arc<ObjectBucket>> = None;
    let mut created_cell: Option<CellId> = None;
    let mut created_owned_head: Option<bucket_cell::lifecycle::UnmadeHead> = None;
    let keeping_token = keeping.token;
    let create_dir = || async {
        host_fs::blocking_async(|| {
            local_cell::create_cell_dir_inode(path)
                .map_err(|err| Failure::local(err, format!("creating {}", path.display())))
        })
        .await
    };
    let made = async {
        match of {
            CellOf::New(_) | CellOf::Minted(_) => {
                created_dir_inode = create_dir().await?;
                created_dir = true;
            }
            CellOf::Named(_) | CellOf::Taken(_) => {
                // Check the directory entry itself with `symlink_metadata` (not `exists`, which
                // follows symlinks) so dangling symlinks still fail `AlreadyExists` immediately
                // before consulting the bucket (board 14867, hotbed review 261).
                match host_fs::aio::symlink_metadata(path).await {
                    Ok(_) => {
                        return Err(Failure::local(
                            std::io::Error::from(std::io::ErrorKind::AlreadyExists),
                            format!("creating {}", path.display()),
                        ));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(Failure::local(err, format!("a stat of {}", path.display())));
                    }
                }
            }
        }
        let url =
            bucket.map_or_else(|| bucket_for_on(host, path), |bucket| Ok(bucket.to_owned()))?;
        let bucket = bucket_formatted_on(host, &url).await?;
        created_bucket = Some(Arc::clone(&bucket));
        // cladefs: a new cell's head is created synchronously by its first opening, in its final
        // form, already taken (`upload::First::Root`).
        let mut root = None;
        let (cell, kind, initial_head, owned_bucket_child) = match of {
            CellOf::New(tenant) => {
                let kind = expected_kind.unwrap_or(cell::Kind::Disk);
                let cell = new_cell(&bucket, tenant).await?;
                root = Some(upload::First::Root {
                    owner: node_local::sim_random_u64().unwrap_or_else(rand::random),
                });
                (cell, kind, None, true)
            }
            CellOf::Minted(cell) => {
                let kind = expected_kind.unwrap_or(cell::Kind::Disk);
                root = Some(upload::First::Root {
                    owner: node_local::sim_random_u64().unwrap_or_else(rand::random),
                });
                (cell, kind, None, true)
            }
            CellOf::Named(cell) => {
                let kind = expected_kind.unwrap_or(cell::Kind::Disk);
                match learn_taken(&bucket, cell, (keeping.token, Some(kind))).await? {
                    Some(read) => {
                        // Head preconditions validated by the read before creating any directory on
                        // disk (board 14867) so stale, deleted, shredded, ephemeral, or wrong-kind
                        // cells fail immediately with zero local disk I/O or R2 recovery.
                        read.head()?;
                        created_dir_inode = create_dir().await?;
                        created_dir = true;
                        (cell, kind, Some(read), false)
                    }
                    None => {
                        created_dir_inode = create_dir().await?;
                        created_dir = true;
                        // Use the conditional `Start::Create` result from `keys::make` so a
                        // losing concurrent `Named` creator never marks another creator's bucket
                        // head as owned (review 437 #2761).
                        let created_head = make_keys_on(host, &bucket, cell).await?;
                        (cell, kind, None, created_head)
                    }
                }
            }
            CellOf::Taken(cell) => {
                match learn_taken(&bucket, cell, (keeping.token, expected_kind)).await? {
                    Some(read) => {
                        let Some(head) = read.head()? else {
                            return Err(bucket_cell::Error::NoCell.into());
                        };
                        let Some(kind) = expected_kind.or(head.kind) else {
                            return Err(bucket_cell::Error::Corrupt(format!(
                                "cell {cell}'s head names no kind"
                            ))
                            .into());
                        };
                        created_dir_inode = create_dir().await?;
                        created_dir = true;
                        (cell, kind, Some(read), false)
                    }
                    None => return Err(bucket_cell::Error::NoCell.into()),
                }
            }
        };
        created_cell = Some(cell);
        // Pre-generate and persist our non-zero taking `holder` into `UNMADE` BEFORE writing
        // `store` and BEFORE calling `head::take`, so a failure or crash after the epoch-1 take
        // (including Peer WAL activation or `made()` failure) still matches `OwnedBy { holder }`
        // and never wedges with `ESTALE`, while any other writer's take is still rejected (review
        // 444 #2813).
        let intended_holder = owned_bucket_child.then(next_holder);
        created_owned_head =
            intended_holder.map(|holder| bucket_cell::lifecycle::UnmadeHead::OwnedBy { holder });
        host_fs::blocking_async(|| -> Result<(), Failure> {
            let description = Description { block_size: BLOCK_SIZE, capacity, cell };
            if let Some(head) = created_owned_head {
                local_cell::create_host_owned_head_with_on(
                    host.local(),
                    path,
                    description,
                    &url,
                    kind,
                    head,
                    |_| Ok(()),
                )?;
            } else {
                local_cell::create_host_on(host.local(), path, description, &url, kind)?;
            }
            Ok(())
        })
        .await?;
        let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
        host_fs::aio::sync_dir(parent.unwrap_or(Path::new(".")))
            .await
            .map_err(|err| Failure::local(err, "syncing a cell directory's parent"))?;
        let recovering = host_fs::blocking_async(|| -> Result<_, Failure> {
            Ok(LocalCell::recover_unmade(host_dir_on(host, path)?)?)
        })
        .await?;
        // Taking an existing cell (`initial_head.is_some()`) remains cancellable until the cell
        // opens; a newly created cell (`initial_head.is_none()`) has already allocated its bucket
        // head/keys and runs to completion (board 5599, board 14867).
        let mut opened = match (initial_head, root) {
            (Some(read), _) => {
                let first = upload::First::Read(Some(read));
                // Boxed, as each opening's large futures are (board 16216).
                let opening = opened_with_head_and_holder_on(
                    host,
                    recovering,
                    keeping,
                    first,
                    intended_holder,
                );
                Box::pin(opening).await?
            }
            (None, first) => {
                let first = first.unwrap_or(upload::First::Read(None));
                let opening = opened_with_head_and_holder_on(
                    host,
                    recovering,
                    keeping,
                    first,
                    intended_holder,
                );
                crate::caller::finish_to_end(Box::pin(opening)).await?
            }
        };
        opened.owned_bucket_child = owned_bucket_child;
        opened.created_dir_inode = created_dir_inode;
        Ok(opened)
    };
    // Leave nothing half made behind. Retire any newly minted root head matching our pre-persisted
    // `created_owned_head` before discarding the local directory via descriptor-bound cleanup
    // (review 439 #2797, review 444 #2813/#2814). Boxed (board 16379): a making's future is large,
    // and every making of a cell, a create's or a take's, is wrapped in several more.
    let made = Box::pin(made).await;
    if made.is_err() && created_dir {
        let retiring = retire_and_discard_created_on(
            host,
            path,
            created_bucket.as_deref(),
            created_cell,
            keeping_token,
            created_dir_inode,
            created_owned_head,
        );
        Box::pin(retiring).await;
    }
    made
}

#[cfg(all(any(test, feature = "testing"), not(madsim)))]
pub async fn create_unmade(
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    bucket: Option<&str>,
    keeping: upload::Options,
) -> Result<Opened, Failure> {
    create_unmade_on(crate::Host::process(), path, capacity, of, kind, bucket, keeping).await
}

/// A new cell made on `host`, a root, its KEK from the host's pool, before its cell first opens.
/// Returns `true` iff this call created the bucket head via conditional `Start::Create` (review
/// 437 #2761).
async fn make_keys_on(
    host: &crate::Host,
    bucket: &ObjectBucket,
    cell: CellId,
) -> Result<bool, Failure> {
    let kms = crate::bucket::kms_on(host)?;
    Ok(bucket_cell::keys::make(
        bucket,
        &kms,
        cell,
        node_local::sim_random_u64().unwrap_or_else(rand::random),
    )
    .await?)
}

/// Reads `cell`'s head to check whether the bucket holds it, returning the [`head::Read`] so the
/// opening immediately after reuses it instead of issuing a second head GET (board 6017). Stops
/// waiting with [`Failure::Cancelled`] if its control call's caller gave up (board 14867).
async fn learn_taken(
    bucket: &ObjectBucket,
    cell: CellId,
    (token, kind): (u64, Option<cell::Kind>),
) -> Result<Option<bucket_cell::head::Read>, Failure> {
    // Refused by what its record says before any state of it is read: a stale, deleted, shredded,
    // ephemeral, or wrong-kind cell's take one GET (board 14867, doc-33, board 16717).
    let takeable = |head: &bucket_cell::layout::Head| -> Result<(), bucket_cell::Error> {
        bucket_cell::head::check_takeable(cell, head, token, kind).map(drop)
    };
    let read = bucket_cell::head::read_unless(bucket, cell, takeable);
    let read = crate::caller::until_gone(read).await.ok_or(Failure::Cancelled)??;
    Ok(read.head()?.is_some().then_some(read))
}

/// Opens the cell directory at `path` on `host` as of its last commit, with the bucket it names.
pub async fn open_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
) -> Result<Opened, Failure> {
    open_with_head_on(host, path, keeping, None).await
}

/// Inspects the closed bucket-backed cell at `path` on `host` strictly read-only without mutating
/// the local directory, taking its bucket head, or fencing an active writer (board 16190,
/// review 719 #4428–#4431, review 724 #4453–#4461, board 16475).
///
/// Wraps `closed_on` in [`crate::caller::until_gone`] so a cancelled caller immediately releases
/// the directory claim (`#4461`).
pub async fn inspect_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
) -> Result<local_cell::InspectedMetadata, Failure> {
    inspect_with_bucket_on(host, path, keeping)
        .await?
        .map(|(meta, _)| meta)
        .ok_or_else(|| bucket_cell::Error::Stale.into())
}

/// Keeps the bucket selected by the claimed directory alongside its metadata so a
/// reader never resolves the directory a second time to decide where to pin.
/// None means a take remains mid-way and requires recovery.
pub async fn inspect_with_bucket_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
) -> Result<Option<(local_cell::InspectedMetadata, Arc<ObjectBucket>)>, Failure> {
    inspect_with_bucket_and_head_on(host, path, keeping, None).await
}

/// A pre-fetched [`bucket_cell::head::Read`] bound to the exact [`ObjectBucket`] instance and
/// [`CellId`] it was read from, so inspect/open paths only reuse it when the claimed or recovered
/// directory resolves to the same bucket and cell.
#[derive(Clone)]
pub struct BoundHead {
    bucket: Arc<ObjectBucket>,
    cell: CellId,
    read: bucket_cell::head::Read,
}

impl BoundHead {
    pub fn new(bucket: Arc<ObjectBucket>, cell: CellId, read: bucket_cell::head::Read) -> Self {
        Self { bucket, cell, read }
    }

    fn into_matching(
        self,
        bucket: &Arc<ObjectBucket>,
        cell: CellId,
    ) -> Option<bucket_cell::head::Read> {
        (Arc::ptr_eq(&self.bucket, bucket) && self.cell == cell).then_some(self.read)
    }
}

enum InitialHead {
    None,
    Raw(bucket_cell::head::Read),
    Bound(BoundHead),
}

/// Like [`inspect_with_bucket_on`], reusing an already-fetched [`BoundHead`] on the first inspect
/// attempt when the claimed directory resolves to the same bucket instance and cell ID.
pub async fn inspect_with_bucket_and_head_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
    initial_head: Option<BoundHead>,
) -> Result<Option<(local_cell::InspectedMetadata, Arc<ObjectBucket>)>, Failure> {
    crate::caller::until_gone(closed_on(host, path)).await.ok_or(Failure::Cancelled)??;
    let claimed = host_fs::blocking_async(|| -> Result<_, Failure> {
        Ok(LocalCell::claim_read_only(host_dir_on(host, path)?)?)
    })
    .await?;
    let url = claimed.bucket().map(str::to_owned);
    let url = url.ok_or_else(|| Failure::msg(format!("{} names no bucket", path.display())))?;
    let bucket =
        bucket_loaded_on(host, &url).await.with_context(|| format!("opening the bucket {url}"))?;
    let runtime = crate::bucket::runtime_on(host)?;
    let initial_head = initial_head.and_then(|bound| bound.into_matching(&bucket, claimed.cell()));
    let meta = upload::inspect_for_read_with_head_on(
        claimed,
        Some(host.local()),
        bucket.clone(),
        keeping,
        &runtime,
        initial_head,
        crate::caller::cancelled(),
    )
    .await?;
    Ok(meta.map(|meta| (meta, bucket)))
}

/// Like [`open_on`], passing an already-fetched [`bucket_cell::head::Read`] to the uploader so
/// callers that already read the head (such as `cladefsd::cells::opened_version`) avoid a
/// redundant bucket GET (board 15702).
pub async fn open_with_head_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
    initial_head: Option<bucket_cell::head::Read>,
) -> Result<Opened, Failure> {
    let initial_head = match initial_head {
        Some(read) => InitialHead::Raw(read),
        None => InitialHead::None,
    };
    open_with_initial_head_on(host, path, keeping, initial_head).await
}

/// Like [`open_with_head_on`], reusing `initial_head` only when the recovered directory resolves
/// to the same bucket instance and cell ID.
pub async fn open_with_bound_head_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
    initial_head: Option<BoundHead>,
) -> Result<Opened, Failure> {
    let initial_head = match initial_head {
        Some(bound) => InitialHead::Bound(bound),
        None => InitialHead::None,
    };
    open_with_initial_head_on(host, path, keeping, initial_head).await
}

async fn open_with_initial_head_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
    initial_head: InitialHead,
) -> Result<Opened, Failure> {
    let keeping = in_copy_at(path, keeping);
    // cladefs: a close of it on this host waited for first, holding no thread (doc-24).
    closed_on(host, path).await?;
    let recovered = host_fs::blocking_async(|| -> Result<_, Failure> {
        Ok(LocalCell::recover(host_dir_on(host, path)?)?)
    })
    .await;
    match recovered {
        Ok(recovering) => {
            // If opening a freshly forked `OwnedUntaken` child directory for the first time (e.g.
            // under `defer_durability_on` in `OPEN_FORK`), bind the intended non-zero taking
            // `holder` in `UNMADE` before `head::take` so a crash or error after the epoch-1 take
            // can still retire our own take without matching any other host's writer (review 444
            // #2812).
            let intended_holder = host_fs::blocking_async(|| -> Result<Option<u64>, Failure> {
                match local_cell::unmade_ownership_host(path) {
                    Ok(local_cell::UnmadeOwnership::OwnedUntaken) => {
                        let holder = next_holder();
                        local_cell::mark_unmade_owned_head_on(
                            path,
                            bucket_cell::lifecycle::UnmadeHead::OwnedBy { holder },
                        )
                        .map_err(|err| {
                            Failure::local(err, format!("recording holder at {}", path.display()))
                        })?;
                        Ok(Some(holder))
                    }
                    Ok(_) => Ok(None),
                    Err(err) => Err(Failure::local(
                        err,
                        format!("reading unmade marker at {}", path.display()),
                    )),
                }
            })
            .await?;
            opened_with_initial_head_and_holder_on(
                host,
                recovering,
                keeping,
                initial_head,
                intended_holder,
            )
            .await
        }
        Err(recover_err) => Err(recover_err),
    }
}

#[cfg(all(any(test, feature = "testing"), not(madsim)))]
pub async fn open(path: &Path, keeping: upload::Options) -> Result<Opened, Failure> {
    open_on(crate::Host::process(), path, keeping).await
}

/// cladefs: returns once no cell of the directory at `path` is closing on `host`, stopping early
/// with [`Failure::Cancelled`] if its control call's caller gave up (board 14867).
async fn closed_on(host: &crate::Host, path: &Path) -> Result<(), Failure> {
    let waited = crate::caller::until_gone(local_cell::closed_on(host.local(), path))
        .await
        .ok_or(Failure::Cancelled)?;
    waited.map_err(|err| Failure::local(err, format!("{}", path.display())))
}

/// `keeping`, for the cell directory at `path`: its taking records which copy it is.
fn in_copy_at(path: &Path, keeping: upload::Options) -> upload::Options {
    upload::Options { copy: Some(copies::at(path)), ..keeping }
}

/// The host directory of the cell at `path` on `host`.
fn host_dir_on(host: &crate::Host, path: &Path) -> Result<HostDir, Failure> {
    HostDir::new_on(host.local(), path)
        .map_err(|err| Failure::local(err, format!("{}", path.display())))
}

/// Opens the cell directory at `path` on `host`, dropping its WAL if another writer diverged.
pub async fn take_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
) -> Result<Opened, Failure> {
    take_with_head_on(host, path, keeping, None).await
}

/// Like [`take_on`], forwarding an already-fetched [`bucket_cell::head::Read`] on the initial
/// open attempt (board 15702).
pub async fn take_with_head_on(
    host: &crate::Host,
    path: &Path,
    keeping: upload::Options,
    initial_head: Option<bucket_cell::head::Read>,
) -> Result<Opened, Failure> {
    match open_with_head_on(host, path, keeping.clone(), initial_head).await {
        Err(Failure::Bucket(bucket_cell::Error::Diverged)) => {
            let recovering = host_fs::blocking_async(|| -> Result<_, Failure> {
                let mut recovering = LocalCell::recover(host_dir_on(host, path)?)?;
                log::warn!(
                    "cladefs: dropping {}'s write-ahead log: another writer moved cell {} past it",
                    path.display(),
                    recovering.cell()
                );
                recovering.drop_wal()?;
                Ok(recovering)
            })
            .await?;
            opened_on(host, recovering, in_copy_at(path, keeping)).await
        }
        opened => opened,
    }
}

fn next_holder() -> u64 {
    loop {
        let holder: u64 = node_local::sim_random_u64().unwrap_or_else(rand::random);
        if holder != 0 {
            return holder;
        }
    }
}

/// The cell `recovering` recovered, opened on `host` with its uploader as `keeping` says.
async fn opened_on(
    host: &crate::Host,
    recovering: Recovering<HostDir>,
    keeping: upload::Options,
) -> Result<Opened, Failure> {
    opened_with_head_and_holder_on(host, recovering, keeping, upload::First::Read(None), None).await
}

/// Like [`opened_with_head_and_holder_on`], resolving an optional [`InitialHead`] against the
/// recovered directory's bucket instance and cell ID before handing it to the uploader.
async fn opened_with_initial_head_and_holder_on(
    host: &crate::Host,
    recovering: Recovering<HostDir>,
    keeping: upload::Options,
    initial_head: InitialHead,
    intended_holder: Option<u64>,
) -> Result<Opened, Failure> {
    let url = recovering.bucket().map(str::to_owned);
    let path = || recovering_path(&recovering);
    let url = url.ok_or_else(|| Failure::msg(format!("{} names no bucket", path())))?;
    let bucket =
        bucket_loaded_on(host, &url).await.with_context(|| format!("opening the bucket {url}"))?;
    let read = match initial_head {
        InitialHead::None => None,
        InitialHead::Raw(read) => Some(read),
        InitialHead::Bound(bound) => bound.into_matching(&bucket, recovering.cell()),
    };
    opened_in_bucket_on(
        host,
        recovering,
        keeping,
        bucket,
        upload::First::Read(read),
        intended_holder,
    )
    .await
}

/// Like [`opened_on`], its head found as `first` says (board 16305), using a
/// caller-supplied non-zero `holder` when given (so newly created roots and forks persist their
/// intended taking holder in `UNMADE` before `head::take`; review 444 #2812/#2813).
async fn opened_with_head_and_holder_on(
    host: &crate::Host,
    recovering: Recovering<HostDir>,
    keeping: upload::Options,
    first: upload::First,
    intended_holder: Option<u64>,
) -> Result<Opened, Failure> {
    let url = recovering.bucket().map(str::to_owned);
    let path = || recovering_path(&recovering);
    let url = url.ok_or_else(|| Failure::msg(format!("{} names no bucket", path())))?;
    let bucket =
        bucket_loaded_on(host, &url).await.with_context(|| format!("opening the bucket {url}"))?;
    opened_in_bucket_on(host, recovering, keeping, bucket, first, intended_holder).await
}

async fn opened_in_bucket_on(
    host: &crate::Host,
    recovering: Recovering<HostDir>,
    keeping: upload::Options,
    bucket: Arc<ObjectBucket>,
    first: upload::First,
    intended_holder: Option<u64>,
) -> Result<Opened, Failure> {
    let runtime = crate::bucket::runtime_on(host)?;
    let holder: u64 = intended_holder.filter(|&h| h != 0).unwrap_or_else(next_holder);
    let token = keeping.token;
    let holding = (holder, keeping);
    let opening = upload::open_first_cancellable(
        recovering,
        options(),
        bucket.clone(),
        holding,
        &runtime,
        first,
        crate::caller::cancelled(),
    );
    // Boxed (board 16379): every opening of a cell, of every kind, waits on it, each wrapper of
    // which held it inline, copied frame by frame onto the stack of what polls it.
    let (local, uploader) = Box::pin(opening).await?;
    Ok(Opened {
        local,
        bucket,
        uploader,
        owned_bucket_child: false,
        created_dir_inode: None,
        holder,
        token,
    })
}

/// The path of the directory `recovering` is of, for what fails of it.
fn recovering_path(recovering: &Recovering<HostDir>) -> String {
    format!("cell {}'s cell directory", recovering.cell())
}

/// Whether `path` is a directory a cell's making, or a fork's, left unmade on `host`: a `stat`
/// that fails, its error, neither (board 14795).
pub fn unmade_on(host: &crate::Host, path: &Path) -> std::io::Result<bool> {
    local_cell::unmade_host_on(host.local(), path)
}

/// Removes what a making that failed left at `path` on `host` (for non-bucket-owned temporary or
/// ephemeral directories without a separately tracked inode).
pub fn discard_on(host: &crate::Host, path: &Path) {
    discarded(host, path, local_cell::remove_unmade_local_only_on(host.local(), path));
}

/// Removes what a making that failed left at `path` on `host`, whose cell's head is ended, or
/// another's: whatever its marker says it owns there.
fn discard_ended_on(host: &crate::Host, path: &Path) {
    discarded(host, path, local_cell::remove_unmade_local_only_force_on(host.local(), path));
}

/// Marks what is at `path` on `host` unmade still, if removing it, `removed`, failed.
fn discarded(host: &crate::Host, path: &Path, removed: anyhow::Result<()>) {
    if let Err(err) = removed {
        log::warn!("cladefs: removing {}, which a making left: {err:#}", path.display());
        if !local_cell::local_removed_despite_error(&err) {
            local_cell::left_unmade_on(host.local(), path);
        }
    }
}

/// Retires any newly minted owned bucket head (matching `owned_head`) before discarding the local
/// directory at `path` via descriptor-bound cleanup, preserving the owned unmade directory on disk
/// if bucket retirement fails transiently while `store` exists so retries can still retire the
/// bucket head (review 439 #2793/#2794/#2797, review 444 #2814/#2815).
pub async fn retire_and_discard_created_on(
    host: &crate::Host,
    path: &Path,
    bucket: Option<&ObjectBucket>,
    expected_cell: Option<CellId>,
    token: u64,
    expected_inode: Option<(u64, u64)>,
    owned_head: Option<bucket_cell::lifecycle::UnmadeHead>,
) {
    if let (Some(head_kind), Some(bucket), Some(cell)) = (owned_head, bucket, expected_cell) {
        match crate::caller::finish_to_end(bucket_cell::lifecycle::delete_unmade_child(
            bucket,
            cell,
            bucket.random_u64(),
            token,
            head_kind,
        ))
        .await
        {
            Ok(_) => {}
            Err(bucket_cell::Error::Stale) => {
                // Another writer already took this cell in the bucket: leave the live
                // bucket head untouched and proceed to descriptor-bound local-only cleanup (never
                // writing `store.deleted`; review 444 #2812/#2815).
                log::warn!(
                    "cladefs: abandoned created cell {cell} at {} already owned by another writer; \
                     leaving bucket head intact",
                    path.display()
                );
            }
            Err(err) => {
                log::warn!(
                    "cladefs: retiring abandoned created cell {cell} at {}: {err:#}",
                    path.display()
                );
                // On a transient bucket error, preserve our verified directory with `owned_head`
                // via its open descriptor when `store` exists so a later retry (or boot staging
                // reaper) can still retire the bucket head (review 439 #2797, review 444 #2814).
                let preserved = host_fs::blocking_async(|| {
                    local_cell::preserve_created_unmade_with_store_on(
                        host.local(),
                        path,
                        expected_inode,
                        expected_cell,
                        head_kind,
                    )
                })
                .await;
                if preserved {
                    return;
                }
            }
        }
    }
    host_fs::blocking_async(|| {
        discard_created_on(host, path, expected_inode, expected_cell, owned_head);
    })
    .await;
}

/// Removes what a cell creation that failed left at `path` on `host` via descriptor-bound cleanup
/// bound to `(expected_inode, expected_cell)`, so a concurrent replacement at `path` is never
/// removed or marked unmade and `store.deleted` is never written (board 15718, review 437
/// #2762/#2763, review 439 #2794, review 444 #2814/#2815).
pub fn discard_created_on(
    host: &crate::Host,
    path: &Path,
    expected_inode: Option<(u64, u64)>,
    expected_cell: Option<CellId>,
    owned_head: Option<bucket_cell::lifecycle::UnmadeHead>,
) {
    local_cell::discard_created_unmade_dir_on(
        host.local(),
        path,
        expected_inode,
        expected_cell,
        owned_head,
    );
}

/// Forks `local`, a cell at a version, to `child` on `host`.
pub async fn fork_on(
    host: &crate::Host,
    local: &LocalCell<HostDir>,
    uploader: &Uploader<HostDir>,
    path: &Path,
    child: Child,
    prepare: impl FnOnce(&mut Making<'_, HostDir>) -> anyhow::Result<()> + Send,
) -> Result<(), Error> {
    fork_with_on(
        host,
        ChildBase::local(local)?,
        ForkSource::Local(local, uploader),
        path,
        child,
        prepare,
        |child, inheriting| uploader.forked(child, inheriting),
    )
    .await
}

/// Only real children need a directory. A named parent supplies these
/// fields directly from the recovered cut and the host bucket.
pub(crate) struct ChildBase {
    pub capacity: u64,
    pub url: String,
    pub kind: bucket_cell::cell::Kind,
}

impl ChildBase {
    fn local(local: &LocalCell<HostDir>) -> Result<Self, Error> {
        Ok(Self {
            capacity: local.description().capacity,
            url: local.bucket().ok_or(Errno::EINVAL)?.to_owned(),
            kind: local.kind().ok_or(Errno::EINVAL)?,
        })
    }
}

pub(crate) enum ForkSource<'a> {
    Local(&'a LocalCell<HostDir>, &'a Uploader<HostDir>),
    Named(&'a upload::VersionSource),
}

impl ForkSource<'_> {
    async fn unfork(&self, host: &crate::Host, child: Child) -> Result<(), Failure> {
        match self {
            Self::Local(_, uploader) => uploader.unfork(child).await,
            Self::Named(source) => {
                bucket_cell::lifecycle::delete_fork(
                    &**source.bucket(),
                    child.cell,
                    child.owner,
                    (next_holder(), token_on(host)?),
                )
                .await?;
                Ok(())
            }
        }
    }
}

/// Shared bucket-fork and local child directory creation used by both at-version forks
/// ([`fork_on`]) and direct version forks of writable cells ([`fork_through_on`]).
pub(crate) async fn fork_with_on<F>(
    host: &crate::Host,
    base: ChildBase,
    source: ForkSource<'_>,
    path: &Path,
    child: Child,
    prepare: impl FnOnce(&mut Making<'_, HostDir>) -> anyhow::Result<()> + Send,
    record: impl FnOnce(Child, bucket_cell::keys::Inheriting) -> F,
) -> Result<(), Error>
where
    F: std::future::Future<Output = Result<(), Failure>>,
{
    let inheriting = match source {
        ForkSource::Local(local, uploader) => {
            may_fork_into(local.description().cell, uploader, child.cell.tenant)?;
            uploader.inheriting(child).await?
        }
        ForkSource::Named(version) => version.inheriting(child).await?,
    };
    let created_inode = host_fs::blocking_async(|| local_cell::create_cell_dir_inode(path))
        .await
        .map_err(|err| match err.kind() {
        std::io::ErrorKind::AlreadyExists => {
            Error::new(anyhow::Error::new(err).context(Errno::EEXIST))
        }
        _ => Error::new(anyhow::Error::new(err).context(format!("creating {}", path.display()))),
    })?;
    let cell = child.cell;
    let failed = |err| fork_failure(cell, err);
    let made = match record(child, inheriting).await {
        Err(err) => Err(failed(err)),
        Ok(()) => {
            host_fs::blocking_async(|| -> anyhow::Result<()> {
                failpoint!("fork::recorded");
                make_child_on(host, base, path, cell, prepare).with_context(|| {
                    format!("forking to cell {cell}: making its cell directory")
                })?;
                failpoint!("fork::made");
                Ok(())
            })
            .await
        }
    };
    let Err(err) = made else { return Ok(()) };
    // Leave nothing half made behind: discard our created directory via descriptor-bound cleanup
    // first (TASK-609: a failed fork leaves no directory on a live host, and a crash during
    // `unfork` leaves no empty directory without `store`), then unfork in the bucket.
    host_fs::blocking_async(|| {
        discard_created_on(
            host,
            path,
            created_inode,
            Some(cell),
            Some(bucket_cell::lifecycle::UnmadeHead::Untaken),
        );
    })
    .await;
    if let Err(why) = source.unfork(host, child).await {
        log::warn!("cladefs: leaving cell {cell}, whose fork failed: {why}");
    }
    Err(Error::new(err))
}

/// cladefs: the cell directory at `path`, of `cell`, made the version `version` on `host`.
pub fn made_version_on(
    host: &crate::Host,
    cell: CellId,
    version: u64,
    path: &Path,
    named: &BTreeSet<u64>,
) {
    let mut made = host.host_cells().versions_made.lock().unwrap();
    made.retain(|&(of, id), _| of != cell || named.contains(&id));
    if named.contains(&version) {
        made.insert((cell, version), path.to_owned());
    }
}

/// cladefs: the versions `ids` of `cell` were dropped on `host`.
pub fn dropped_versions_on(host: &crate::Host, cell: CellId, ids: &BTreeSet<u64>) {
    host.host_cells()
        .versions_made
        .lock()
        .unwrap()
        .retain(|&(of, id), _| of != cell || !ids.contains(&id));
}

/// cladefs: the cell directory at `path` on `host` goes: its versions are read from the bucket alone.
/// Whatever removes one calls this, or the host looks for it at each opening of those versions.
pub fn forget_directory_on(host: &crate::Host, path: &Path) {
    host.host_cells().versions_made.lock().unwrap().retain(|_, of| of != path);
}

/// cladefs: how many versions it says this process made, which the tests bound.
#[cfg(test)]
pub fn versions_made() -> usize {
    crate::Host::process().host_cells().versions_made.lock().unwrap().len()
}

/// cladefs: where the cell `host` made the version `version` of `cell` of is, if it did.
pub fn version_made_of_on(host: &crate::Host, cell: CellId, version: u64) -> Option<PathBuf> {
    host.host_cells().versions_made.lock().unwrap().get(&(cell, version)).cloned()
}

/// cladefs: the error of a fork to `cell` that failed with `err`: `EEXIST` for an ID another cell
/// has, `ENOENT` for a version deleted, `EACCES` for another tenant's version not shared; and
/// `ESTALE` for an ephemeral fork of a host whose incarnation was decommissioned (board 8519).
fn fork_failure(cell: CellId, err: Failure) -> anyhow::Error {
    match err {
        Failure::Bucket(bucket_cell::Error::IdTaken(_)) => taken(cell),
        Failure::VersionDropped => anyhow::Error::new(Errno::ENOENT)
            .context(format!("forking to cell {cell}: the version was deleted")),
        // cladefs: another tenant's version, not shared (TASK-395.7).
        Failure::Bucket(refused @ bucket_cell::Error::NotShared(_)) => {
            anyhow::Error::new(Errno::EACCES).context(format!("forking to cell {cell}: {refused}"))
        }
        Failure::Bucket(refused @ bucket_cell::Error::Decommissioned(_)) => {
            anyhow::Error::new(Errno::ESTALE).context(format!("forking to cell {cell}: {refused}"))
        }
        // Kept as it is, for its errno (`bucket::bucket_error_errno`'s `ENOTSUP` / `EINVAL`).
        Failure::Bucket(
            err @ (bucket_cell::Error::Format { .. }
            | bucket_cell::Error::BucketFormat(_)
            | bucket_cell::Error::EvidenceFormat(_)
            | bucket_cell::Error::Metadata(_)),
        ) => anyhow::Error::new(err).context(format!("forking to cell {cell}")),
        err => anyhow::anyhow!("forking to cell {cell}: {err}"),
    }
}

/// cladefs: forks `local`, at a version, to `child`, an ephemeral cell on `host`.
pub async fn fork_ephemeral_on(
    host_ctx: &crate::Host,
    local: &LocalCell<HostDir>,
    uploader: &Uploader<HostDir>,
    path: &Path,
    child: Child,
    prepare: impl FnOnce(&mut Making<'_, HostDir>) -> anyhow::Result<()> + Send,
) -> Result<(), Error> {
    may_fork_into(local.description().cell, uploader, child.cell.tenant)?;
    if !uploader.is_at_version() {
        return Err(Errno::EINVAL.into());
    }
    fork_ephemeral_from(
        host_ctx,
        ChildBase::local(local)?,
        &uploader.version_source()?,
        path,
        child,
        prepare,
    )
    .await
}

pub(crate) async fn fork_ephemeral_from(
    host_ctx: &crate::Host,
    ChildBase { capacity, url, kind }: ChildBase,
    uploader: &upload::VersionSource,
    path: &Path,
    child: Child,
    prepare: impl FnOnce(&mut Making<'_, HostDir>) -> anyhow::Result<()> + Send,
) -> Result<(), Error> {
    let host = crate::ephemeral_host::host_on(host_ctx)?;
    let on = OnHost { incarnation: host.incarnation(), copy: copies::at(path) };
    let inheriting = uploader.inheriting(child).await?;
    make_dir(path)?;
    let cell = child.cell;
    let _ephemeral_guard = crate::halt::begin_ephemeral_on(host_ctx, cell);
    let made = match uploader.forked_ephemeral(child, kind, inheriting, on).await {
        Err(err) => Err(fork_failure(cell, err)),
        Ok((checkpoint, ring)) => {
            host_fs::blocking_async(|| -> anyhow::Result<()> {
                let description = Description { block_size: BLOCK_SIZE, capacity, cell };
                local_cell::create_host_ephemeral_on(
                    host_ctx.local(),
                    path,
                    description,
                    &url,
                    kind,
                    &checkpoint,
                    ring.try_encrypting()?,
                    |making| {
                        prepare(making)?;
                        durable_in_parent(making, path);
                        Ok(())
                    },
                )
                .with_context(|| format!("forking to ephemeral cell {cell}: its cell directory"))?;
                local_cell::made_host_on(host_ctx.local(), path)?;
                Ok(())
            })
            .await
        }
    };
    let Err(err) = made else { return Ok(()) };
    log::warn!("cladefs: forking ephemeral cell {cell} at {}: {err:#}", path.display());
    match bucket_loaded_on(host_ctx, &url).await {
        Ok(bucket) => unmake_ephemeral(host_ctx, path, &bucket, (cell, child.owner)).await,
        Err(why) => log::warn!("cladefs: ending failed ephemeral fork {cell}: {why:#}"),
    }
    Err(Error::new(err))
}

/// Undoes the making at `path` on `host` of the new ephemeral cell `cell`, which failed: its head
/// ended, as `holder`, then its directory removed, which alone would say after a crash that there is
/// one (board 19989). Marked unmade first, however far its making got: its host may die while the
/// bucket is out, which this waits for, and the next start clears what is marked. Its caller clears
/// what this can't.
async fn unmake_ephemeral(
    host: &crate::Host,
    path: &Path,
    bucket: &ObjectBucket,
    (cell, holder): (CellId, u64),
) {
    let untaken = Some(bucket_cell::lifecycle::UnmadeHead::Untaken);
    let marking = || local_cell::left_unmade_with_ownership_on(host.local(), path, untaken);
    host_fs::blocking_async(marking).await;
    let on = on_host(host, path);
    match bucket_cell::lifecycle::delete_ephemeral(bucket, cell, on, holder).await {
        // Another's, it is not the directory's to say.
        Ok(_) | Err(bucket_cell::Error::Stale) => {
            host_fs::blocking_async(|| discard_ended_on(host, path)).await;
        }
        Err(why) => {
            log::warn!("cladefs: ending the head of {cell}, whose making failed: {why:#}");
        }
    }
}

/// cladefs: makes the directory at `path` for a fork's cell: `EEXIST` if anything is there.
fn make_dir(path: &Path) -> Result<(), Error> {
    upload::blocking(|| local_cell::create_cell_dir(path)).map_err(|err| match err.kind() {
        std::io::ErrorKind::AlreadyExists => {
            Error::new(anyhow::Error::new(err).context(Errno::EEXIST))
        }
        _ => Error::new(anyhow::Error::new(err).context(format!("creating {}", path.display()))),
    })
}

/// cladefs: the ephemeral cell directory at `path` of `host`, as its cell's head names it.
pub fn on_host(host: &crate::Host, path: &Path) -> OnHost {
    let incarnation = crate::ephemeral_host::incarnation_on(host);
    OnHost { incarnation, copy: copies::at(path) }
}

/// cladefs: creates a standalone (parentless) host-local ephemeral cell of `kind` and `capacity`
/// bytes at `path` on `host`, the new cell `of` says ([`CellOf::New`] or [`CellOf::Minted`];
/// `EINVAL` for one the bucket may have: none is taken so), unmade until the caller marks it
/// whole: encrypted under a tenant-wrapped cell KEK via the host's KMS, writing nothing to the
/// bucket and holding no bucket reference or `[disk].ephemeral_journal` entry.
pub async fn create_ephemeral_unmade_on(
    host: &crate::Host,
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    keeping: &upload::Options,
) -> Result<(Arc<LocalCell<HostDir>>, Arc<ObjectBucket>, bucket_cell::keys::RingHold), Failure> {
    let url = bucket_for_on(host, path)?;
    let bucket =
        bucket_loaded_on(host, &url).await.with_context(|| format!("opening the bucket {url}"))?;
    let cell = match of {
        CellOf::New(tenant) => new_cell(&bucket, tenant).await?,
        CellOf::Minted(cell) => cell,
        CellOf::Named(_) | CellOf::Taken(_) => {
            return Err(Failure::from(anyhow::Error::new(Errno::EINVAL)));
        }
    };
    let _ephemeral_guard = crate::halt::begin_ephemeral_on(host, cell);
    let runtime = crate::bucket::runtime_on(host)?;
    let owner = node_local::sim_random_u64().unwrap_or_else(rand::random);
    let on = on_host(host, path);
    // Before its head, as a fork's is: a crash between the two leaves what says there may be one.
    host_fs::blocking_async(|| local_cell::create_cell_dir(path))
        .await
        .map_err(|err| Failure::local(err, format!("creating {}", path.display())))?;
    let heading =
        upload::create_standalone_ephemeral(&*bucket, &runtime, cell, capacity, owner, kind, on);
    let (checkpoint, ring, ring_hold) = match heading.await {
        Ok(headed) => headed,
        Err(err) => {
            unmake_ephemeral(host, path, &bucket, (cell, owner)).await;
            return Err(err);
        }
    };
    let made = host_fs::blocking_async(|| -> anyhow::Result<LocalCell<HostDir>> {
        let description = Description { block_size: BLOCK_SIZE, capacity, cell };
        local_cell::create_host_ephemeral_on(
            host.local(),
            path,
            description,
            &url,
            kind,
            &checkpoint,
            ring.try_encrypting()?,
            |making| {
                durable_in_parent(making, path);
                Ok(())
            },
        )
        .with_context(|| {
            format!("creating standalone ephemeral cell {cell}: its cell directory")
        })?;
        let recovering = LocalCell::recover_unmade(host_dir_on(host, path)?)?;
        let opening = local_cell::EphemeralOpening {
            parent: None,
            keys: ring,
            cache: keeping.cache.clone(),
            held: keeping.held.clone(),
        };
        recovering.open_ephemeral(options(), opening)
    })
    .await;
    match made {
        Ok(local) => Ok((Arc::new(local), bucket, ring_hold)),
        Err(err) => {
            drop(ring_hold);
            unmake_ephemeral(host, path, &bucket, (cell, owner)).await;
            Err(Failure::from(err))
        }
    }
}

/// cladefs: creates a standalone (parentless) host-local ephemeral cell at `path` on `host`, as
/// [`create_ephemeral_unmade_on`] does, marked whole (`made`).
pub async fn create_ephemeral_on(
    host: &crate::Host,
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    keeping: &upload::Options,
) -> Result<(Arc<LocalCell<HostDir>>, Arc<ObjectBucket>, bucket_cell::keys::RingHold), Failure> {
    let (local, bucket, ring_hold) =
        create_ephemeral_unmade_on(host, path, capacity, of, kind, keeping).await?;
    if let Err(err) = host_fs::blocking_async(|| local.made()).await {
        let cell = local.description().cell;
        let holder = bucket_cell::Bucket::random_u64(&*bucket);
        // Error path: best-effort close before discarding the unmade directory.
        let _ = local.close().await;
        drop((local, ring_hold));
        unmake_ephemeral(host, path, &bucket, (cell, holder)).await;
        return Err(Failure::from(err));
    }
    Ok((local, bucket, ring_hold))
}

/// cladefs: opens the ephemeral cell at `path` on `host`.
pub async fn open_ephemeral_on(
    host: &crate::Host,
    path: &Path,
    keeping: &upload::Options,
) -> Result<
    (
        Arc<LocalCell<HostDir>>,
        Arc<ObjectBucket>,
        bucket_cell::keys::RingHold,
        Option<upload::Forked>,
    ),
    Failure,
> {
    closed_on(host, path).await?;
    let recovering = host_fs::blocking_async(|| -> Result<_, Failure> {
        let dir = host_dir_on(host, path)?;
        Ok(LocalCell::recover(dir)?)
    })
    .await?;
    let cell = recovering.cell();
    let _ephemeral_guard = crate::halt::begin_ephemeral_on(host, cell);
    let url = recovering.bucket().map(str::to_owned);
    let url = url.ok_or_else(|| Failure::msg(format!("{} names no bucket", path.display())))?;
    let bucket =
        bucket_loaded_on(host, &url).await.with_context(|| format!("opening the bucket {url}"))?;
    // Verify `<cell>head` ownership in the bucket: refuse opening cells owned by another host
    // incarnation, deleted/abandoned, or persistent; and a directory that isn't the one the
    // cell is in, which a hand-over left or staged.
    let my_inc = crate::ephemeral_host::incarnation_on(host);
    let head = bucket_cell::head::get(&*bucket, cell).await?;
    match head {
        None => {
            return Err(Failure::from(anyhow::Error::new(Errno::ESTALE)));
        }
        Some(head) if head.deleted() => {
            return Err(Failure::from(anyhow::Error::new(Errno::ESTALE)));
        }
        Some(head)
            if head.copy != Some(copies::at(path)) || head.ephemeral_owner != Some(my_inc) =>
        {
            return Err(Failure::from(anyhow::Error::new(Errno::EBUSY)));
        }
        Some(_) => {}
    }
    let runtime = crate::bucket::runtime_on(host)?;
    let held = (keeping.cache.clone(), keeping.held.clone());
    let opened = upload::open_ephemeral_cancellable(
        recovering,
        options(),
        bucket.clone(),
        &runtime,
        held,
        crate::caller::cancelled(),
    );
    let (local, keys, forked) = opened.await?;
    Ok((local, bucket, keys, forked))
}

/// cladefs: whether the cell directory at `path` is an ephemeral cell's (doc-25, TASK-698.3): no
/// description there is none, which what opens it next says its own way; one that fails to read
/// fails, never taken for a cell kept in the bucket (board 14795).
pub fn is_ephemeral(path: &Path) -> Result<bool, Error> {
    match local_cell::host_ephemeral(path) {
        Ok(ephemeral) => Ok(ephemeral),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(false)
        }
        Err(err) => Err(Error::new(err)),
    }
}

/// The error of a fork to `cell`, whose ID another cell has in the bucket.
fn taken(cell: CellId) -> anyhow::Error {
    let refused = format!("forking to cell {cell}: another cell has its ID");
    anyhow::Error::new(Errno::EEXIST).context(refused)
}

/// Makes the cell directory of `cell` on `host`.
fn make_child_on(
    host: &crate::Host,
    ChildBase { capacity, url, kind }: ChildBase,
    path: &Path,
    cell: CellId,
    prepare: impl FnOnce(&mut Making<'_, HostDir>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let description = Description { block_size: BLOCK_SIZE, capacity, cell };
    // cladefs: in a span of its own, its files and directories synced on the host's disk, which a
    // fork's caller waits for: a disk that stalls a sync shows as what the fork waited for (board
    // 16616).
    let span = bucket_cell::trace::Span::start("store.make_child");
    span.set_cell(cell);
    span.run(|| {
        local_cell::create_host_owned_with_on(host.local(), path, description, &url, kind, |m| {
            prepare(m)?;
            durable_in_parent(m, path);
            Ok(())
        })?;
        local_cell::made_host_on(host.local(), path)?;
        Ok(())
    })
}

/// cladefs: has `making`, of the cell directory at `path`, make the directory's entry in its parent
/// durable with the rest of it (board 7420): a fork's, which its maker made.
fn durable_in_parent(making: &mut Making<'_, HostDir>, path: &Path) {
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
    let parent = parent.unwrap_or(Path::new(".")).to_owned();
    // sync host_fs: `Making::also` takes a synchronous callback for parent-dir fsync during sync
    // cell creation.
    making.also("the cell directory's parent", move || host_fs::File::open(&parent)?.sync_all());
}

/// Maps `local_cell::TombstonedDir` I/O contention errors (`WouldBlock` / `EBUSY`) to
/// `Errno::EBUSY` while preserving other errors.
fn map_tombstone_err(err: anyhow::Error) -> Error {
    let is_busy = err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            io.kind() == std::io::ErrorKind::WouldBlock || io.raw_os_error() == Some(libc::EBUSY)
        })
    });
    if is_busy { Error::new(err.context(Errno::EBUSY)) } else { Error::new(err) }
}

/// Whether deletion should also delete the cell's bucket branch (board 15630, review 405 #2477).
#[derive(Clone, Copy)]
pub enum DeleteTarget<'a> {
    /// Local-only drop (`DropCell`): removes the local directory without deleting the bucket
    /// branch.
    LocalOnly,
    /// Full deletion (`DeleteCell`, `Storage::delete_on`): deletes the bucket branch (preferring
    /// any bucket URL recorded in `store`/`store.deleted`, else this fallback bucket) and never
    /// reports `Ok(DeleteOutcome::Deleted)` on an unmarked directory lacking metadata.
    Bucket(Option<&'a ObjectBucket>),
}

/// Outcome of [`delete_on_target`] distinguishing complete deletion from local cleanup of an
/// unmarked directory whose metadata was already gone (hotbed review 405 #2474).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// Both the bucket branch (when requested) and the local directory were deleted.
    Deleted,
    /// The local unmarked directory was removed, but neither `store` nor `store.deleted` remained
    /// to delete any bucket branch: callers should clear path-local state and return `ENOENT`.
    LocalRemovedMissingMetadata,
}

/// Deletes the cell directory at `path` on `host`, which nothing has open.
pub async fn delete_on(
    host_ctx: &crate::Host,
    path: &Path,
    bucket: Option<&ObjectBucket>,
    token: impl Fn() -> Result<u64, Failure>,
) -> Result<(), Error> {
    let target = match bucket {
        Some(bucket) => DeleteTarget::Bucket(Some(bucket)),
        None => DeleteTarget::LocalOnly,
    };
    match delete_on_target(host_ctx, path, target, token).await? {
        DeleteOutcome::Deleted => Ok(()),
        DeleteOutcome::LocalRemovedMissingMetadata => Err(Errno::ENOENT.into()),
    }
}

/// Deletes the cell directory at `path` on `host` with explicit bucket-delete intent
/// ([`DeleteTarget`]) and distinguishes complete deletion from local cleanup of an unmarked
/// directory lacking metadata ([`DeleteOutcome`]; board 15630, hotbed review 405 #2474, #2477).
pub async fn delete_on_target(
    host_ctx: &crate::Host,
    path: &Path,
    target: DeleteTarget<'_>,
    token: impl Fn() -> Result<u64, Failure>,
) -> Result<DeleteOutcome, Error> {
    let bucket = match target {
        DeleteTarget::LocalOnly => None,
        DeleteTarget::Bucket(bucket) => bucket,
    };
    // An ephemeral cell's ownership lives solely in `<cell>head`. CAS `<cell>head`
    // to `Head::FINAL` (refusing if owned by another host, or persistent), then remove the local directory.
    if host_fs::blocking_async(|| is_ephemeral(path)).await? {
        delete_with_on(host_ctx, path, async |dir, cell| {
            if matches!(target, DeleteTarget::LocalOnly) {
                return Ok(());
            }
            let opened_bucket =
                match host_fs::blocking_async(|| local_cell::host_bucket(dir)).await? {
                    Some(url) => Some(
                        bucket_loaded_on(host_ctx, &url)
                            .await
                            .with_context(|| format!("opening bucket {url}"))?,
                    ),
                    None => None,
                };
            let Some(target_bucket) = opened_bucket.as_deref().or(bucket) else {
                return Err(Failure::Local(Arc::new(anyhow::Error::new(Errno::EBUSY).context(
                    format!("deleting ephemeral cell {cell} at {}: no bucket", dir.display()),
                ))));
            };
            let on = on_host(host_ctx, path);
            let holder = bucket_cell::Bucket::random_u64(target_bucket);
            match bucket_cell::lifecycle::delete_ephemeral(target_bucket, cell, on, holder).await {
                Ok(_) => Ok(()),
                Err(bucket_cell::Error::Stale) => Err(Failure::Local(Arc::new(
                    anyhow::Error::new(Errno::EBUSY).context(format!(
                        "ephemeral cell {cell} at {} is migrating, owned elsewhere, or persistent",
                        dir.display()
                    )),
                ))),
                Err(err) => Err(err.into()),
            }
        })
        .await?;
        return Ok(DeleteOutcome::Deleted);
    }
    // Retry of an ephemeral deletion whose `store` was already renamed to `store.deleted`:
    // idempotently ensure `<cell>head` is ended, then remove the local directory.
    let described =
        host_fs::aio::exists(path.join(local_cell::DESCRIPTION)).await.map_err(Error::new)?;
    if !described
        && let Some((cell, bucket_url)) =
            host_fs::blocking_async(|| local_cell::host_deleted_ephemeral_cell(path))
                .await
                .map_err(Error::new)?
    {
        if matches!(target, DeleteTarget::Bucket(_)) {
            let opened_bucket = match bucket_url {
                Some(url) => Some(
                    bucket_loaded_on(host_ctx, &url)
                        .await
                        .with_context(|| format!("opening bucket {url}"))
                        .map_err(Error::new)?,
                ),
                None => None,
            };
            if let Some(target_bucket) = opened_bucket.as_deref().or(bucket) {
                let on = on_host(host_ctx, path);
                let holder = bucket_cell::Bucket::random_u64(target_bucket);
                match bucket_cell::lifecycle::delete_ephemeral(target_bucket, cell, on, holder)
                    .await
                {
                    Ok(_) => {}
                    Err(bucket_cell::Error::Stale) => {
                        return Err(Error::new(anyhow::Error::new(Errno::EBUSY).context(format!(
                            "ephemeral cell {cell} at {} is migrating, owned elsewhere, or persistent",
                            path.display()
                        ))));
                    }
                    Err(err) => return Err(Error::new(err)),
                }
            }
        }
        delete_with_known_on(host_ctx, path, Some(cell), async |_, _| Ok(())).await?;
        return Ok(DeleteOutcome::Deleted);
    }
    // Board 15630: when `DeleteCell`, `DropCell`, or `Storage::delete_on` resumes an interrupted
    // deletion whose `store` is already absent (renamed to `store.deleted` or unlinked), hold an
    // exclusively locked, descriptor-bound `TombstonedDir` (`flock` + in-process claim +
    // `openat`/`unlinkat` + parent-locked `rmdir`) across bucket I/O and local removal for BOTH
    // `DeleteTarget::Bucket` and `DeleteTarget::LocalOnly` so no concurrent retry can bypass the
    // lock or damage a replacement cell directory (hotbed review 404 #2462, review 405 #2472–#2477,
    // review 406 #2478–#2483).
    if !described {
        return delete_tombstoned_on(host_ctx, path, target, &token).await;
    }
    // Live non-ephemeral cell: delete through `delete_live_with_on`, which reads `LiveCellMeta`
    // (`cell`, `version`, `bucket`, `token`) coherently from the single claimed directory fd
    // rather than re-reading by pathname (hotbed review 406 #2480, review 407 #2488). If `store`
    // vanished before claim (`Ok(false)`), fall through to `delete_tombstoned_on` rather than
    // skipping bucket deletion on a tombstoned directory.
    let deleted_live = delete_live_with_on(host_ctx, path, async |dir, meta| match target {
        DeleteTarget::LocalOnly => Ok(()),
        DeleteTarget::Bucket(fallback_bucket) => {
            if meta.version.is_some() {
                return Ok(());
            }
            let opened_bucket = match meta.bucket {
                Some(url) => Some(
                    bucket_loaded_on(host_ctx, &url)
                        .await
                        .with_context(|| format!("opening bucket {url}"))?,
                ),
                None => None,
            };
            let Some(target_bucket) = opened_bucket.as_deref().or(fallback_bucket) else {
                return Err(Failure::Local(Arc::new(anyhow::Error::new(Errno::EIO).context(
                    format!(
                        "bucket-backed cell {} at {} has no bucket URL",
                        meta.cell,
                        dir.display()
                    ),
                ))));
            };
            let token = meta.token.map_or_else(&token, Ok)?;
            local_cell::upload::delete_cell(target_bucket, meta.cell, token).await
        }
    })
    .await?;
    if !deleted_live {
        return delete_tombstoned_on(host_ctx, path, target, &token).await;
    }
    Ok(DeleteOutcome::Deleted)
}

async fn delete_tombstoned_on(
    host_ctx: &crate::Host,
    path: &Path,
    target: DeleteTarget<'_>,
    token: &impl Fn() -> Result<u64, Failure>,
) -> Result<DeleteOutcome, Error> {
    let Some(tombstoned) =
        host_fs::blocking_async(|| local_cell::TombstonedDir::lock_on(host_ctx.local(), path))
            .await
            .map_err(map_tombstone_err)?
    else {
        return Err(Errno::ENOENT.into());
    };
    let kind =
        host_fs::blocking_async(|| tombstoned.deleted_kind()).await.map_err(map_tombstone_err)?;
    match kind {
        local_cell::DeletedKind::Ephemeral(_, _) => {
            // An ephemeral tombstone appeared after our initial check; refuse `EBUSY` so the
            // caller retries through the ephemeral retirement path.
            Err(Errno::EBUSY.into())
        }
        local_cell::DeletedKind::Bucket { cell, token: placed, version, bucket: bucket_url } => {
            if let DeleteTarget::Bucket(fallback_bucket) = target
                && version.is_none()
            {
                let opened_bucket = match bucket_url.as_deref() {
                    Some(url) => Some(
                        bucket_loaded_on(host_ctx, url)
                            .await
                            .with_context(|| format!("opening bucket {url}"))
                            .map_err(Error::new)?,
                    ),
                    None => None,
                };
                let Some(target_bucket) = opened_bucket.as_deref().or(fallback_bucket) else {
                    return Err(Error::new(anyhow::Error::new(Errno::EIO).context(format!(
                        "tombstoned bucket cell {cell} at {} has no bucket URL",
                        path.display()
                    ))));
                };
                let token = placed.map_or_else(token, Ok).map_err(Error::from)?;
                local_cell::upload::delete_cell(target_bucket, cell, token).await.map_err(
                    |failure| match crate::bucket::errno(&failure) {
                        Some(errno) => Error::new(anyhow::Error::from(failure).context(errno)),
                        None => Error::from(failure),
                    },
                )?;
            }
            let removed = host_fs::blocking_async(move || {
                tombstoned.remove(host_ctx.local(), local_cell::ExpectedTombstone::BucketCell(cell))
            })
            .await;
            if removed.is_ok()
                || removed.as_ref().is_err_and(local_cell::local_removed_despite_error)
            {
                // cladefs: clear version bookkeeping even when parent sync fails after `rmdir`
                // (hotbed review 405 #2473, review 406 #2483).
                forget_directory_on(host_ctx, path);
                // Reclaim what is free now. No caller needs the reclaimed count.
                let _ = host_ctx.cache().evict_owned_cell(cell, None);
            }
            removed.map_err(map_tombstone_err)?;
            Ok(DeleteOutcome::Deleted)
        }
        local_cell::DeletedKind::None => {
            let unmade = host_fs::blocking_async(|| tombstoned.unmade_marked(host_ctx.local()))
                .await
                .map_err(Error::new)?;
            let removed = host_fs::blocking_async(move || {
                tombstoned.remove(host_ctx.local(), local_cell::ExpectedTombstone::NoneOnly)
            })
            .await;
            if removed.is_ok()
                || removed.as_ref().is_err_and(local_cell::local_removed_despite_error)
            {
                forget_directory_on(host_ctx, path);
            }
            removed.map_err(map_tombstone_err)?;
            Ok(if matches!(target, DeleteTarget::LocalOnly) || unmade {
                DeleteOutcome::Deleted
            } else {
                DeleteOutcome::LocalRemovedMissingMetadata
            })
        }
    }
}

fn map_delete_host_err(err: anyhow::Error) -> Error {
    // Its errno, if deleting the cell elsewhere failed with one: `ESTALE` for a cell a later
    // placement holds, or `EBUSY` for a cell whose bucket head is persistent (board 15065),
    // or `TombstonedDir` contention (`WouldBlock` / `EBUSY`).
    let failure = err.chain().find_map(|cause| cause.downcast_ref::<Failure>());
    let errno = failure.and_then(|failure| {
        crate::bucket::errno(failure).or_else(|| match failure {
            Failure::Local(inner) => {
                inner.chain().find_map(|cause| cause.downcast_ref::<Errno>()).copied()
            }
            _ => None,
        })
    });
    match errno {
        Some(errno) => Error::new(err.context(errno)),
        None => map_tombstone_err(err),
    }
}

async fn delete_live_with_on(
    host: &crate::Host,
    path: &Path,
    elsewhere: impl AsyncFnOnce(&Path, local_cell::LiveCellMeta) -> Result<(), Failure>,
) -> Result<bool, Error> {
    if !host_fs::aio::exists(path).await.map_err(Error::new)? {
        return Err(Errno::ENOENT.into());
    }
    let cell_id = std::sync::Mutex::new(None);
    let deleting = async |meta: local_cell::LiveCellMeta| -> anyhow::Result<()> {
        *cell_id.lock().unwrap() = Some(meta.cell);
        failpoint!("delete::elsewhere");
        Ok(elsewhere(path, meta).await?)
    };
    let deleted = local_cell::delete_live_host_on(host.local(), path, deleting).await;
    if matches!(deleted, Ok(true))
        || deleted.as_ref().is_err_and(local_cell::local_removed_despite_error)
    {
        forget_directory_on(host, path);
        if let Some(cell) = *cell_id.lock().unwrap() {
            // Reclaim what is free now. No caller needs the reclaimed count.
            let _ = host.cache().evict_owned_cell(cell, None);
        }
    }
    deleted.map_err(map_delete_host_err)
}

#[cfg(all(test, not(madsim)))]
pub async fn delete(
    path: &Path,
    bucket: Option<&ObjectBucket>,
    token: impl Fn() -> Result<u64, Failure>,
) -> Result<(), Error> {
    delete_on(crate::Host::process(), path, bucket, token).await
}

/// Deletes the cell directory at `path` on `host`, `elsewhere` deleting its cell where else it is
/// kept.
pub async fn delete_with_on(
    host: &crate::Host,
    path: &Path,
    elsewhere: impl AsyncFnOnce(&Path, CellId) -> Result<(), Failure>,
) -> Result<(), Error> {
    delete_with_known_on(host, path, None, elsewhere).await
}

/// Like [`delete_with_on`], carrying an optional `known_cell` ID (e.g. from an ephemeral
/// tombstone) so sole-owned extents are evicted from `ExtentCache` even when resuming a deletion
/// whose `store` description was already renamed away before `delete_host_on` runs (board 15816,
/// review 461 #2944).
async fn delete_with_known_on(
    host: &crate::Host,
    path: &Path,
    known_cell: Option<CellId>,
    elsewhere: impl AsyncFnOnce(&Path, CellId) -> Result<(), Failure>,
) -> Result<(), Error> {
    if !host_fs::aio::exists(path).await.map_err(Error::new)? {
        return Err(Errno::ENOENT.into());
    }
    let cell_id = std::sync::Mutex::new(None);
    let deleting = async |cell| -> anyhow::Result<()> {
        *cell_id.lock().unwrap() = Some(cell);
        failpoint!("delete::elsewhere");
        Ok(elsewhere(path, cell).await?)
    };
    let deleted = local_cell::delete_host_on(host.local(), path, deleting).await;
    if deleted.is_ok() || deleted.as_ref().is_err_and(local_cell::local_removed_despite_error) {
        // cladefs: what it made versions of is gone (TASK-610), even if syncing the parent
        // directory failed after `rmdir` (hotbed review 406 #2483).
        forget_directory_on(host, path);
        if let Some(cell) = (*cell_id.lock().unwrap()).or(known_cell) {
            // Reclaim what is free now. No caller needs the reclaimed count.
            let _ = host.cache().evict_owned_cell(cell, None);
        }
    }
    deleted.map_err(map_delete_host_err)
}
