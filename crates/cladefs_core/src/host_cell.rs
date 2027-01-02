// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Cells in the host's directories, as both of cladefs's host stacks keep them: the images
//! [`Storage`](crate::Storage) mounts, and the cells [`OpenCell`](crate::OpenCell) serves a
//! guest. Either makes, opens, forks and deletes its cells here, so that both do it alike. Neither
//! collects them: what their segments hold that no extent is in leaves with the segments, once
//! acknowledged in the bucket, whose collector takes it back (TASK-165.8).
//!
//! Every cell directory keeps its cell in a bucket (TASK-165.6): one made on a host of cladefs's
//! system, this host's (`[bucket].url`); one made elsewhere, as an image of the cladefs CLI's or a
//! test's is, a file bucket of its own, beside its directory, which its forks share ([`create`]).
//! Opening a cell directory opens its bucket ([`Opened`]), the one this process has of that URL
//! ([`bucket`]).
//!
//! What a directory is, the cell in it, the bucket of it, and whether it is whole, its host alone
//! knows, in memory (`local_cell::CellDir`): a making that fails, or whose caller gives up, and a
//! deletion, leave a directory that is no cell's from then on, whose head and files go at once or at
//! a later try ([`finish_removal_on`]).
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
use bucket_cell::lifecycle::{OnHost, UnmadeHead};
use bucket_cell::object_bucket::ObjectBucket;
use local_cell::upload::{self, Failure, Uploader};
use local_cell::{
    CellDir, Described, Description, HostDir, LocalCell, MakingDir, Options, Recovering, Stage,
};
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
/// (`LiveCell::fork_to`).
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
/// (`LiveCell::fork_to`): of a new cell of its tenant's. Random, not next to its parent's: an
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

/// A cell directory opened ([`open`]), with the bucket its cell is kept in, and its uploader, which
/// took the cell's head, or holds its version (TASK-165.9).
pub struct Opened {
    pub local: Arc<LocalCell<HostDir>>,
    pub bucket: Arc<ObjectBucket>,
    pub uploader: Uploader<HostDir>,
}

impl Opened {
    /// cladefs: places this already-open cell at `token`, through what is open of it.
    pub fn place(&self, host: &crate::Host, token: u64) -> anyhow::Result<()> {
        local_cell::place_open_cell(host.local(), &self.local, token)?;
        Ok(())
    }

    /// cladefs: closes it, its uploader stopped (`Uploader::close`), and returns once nothing of it
    /// holds the cell open, which may be opened again at once (TASK-685.3).
    pub async fn close(self) {
        let Opened { local, bucket, uploader } = self;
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

/// The URL of the bucket that the cell in the directory at `path` on `host` is kept in, or the one
/// that was in it, while it is removed: none if no cell is there.
fn bucket_url_at_on(host: &crate::Host, path: &Path) -> Option<String> {
    host.local().cell_dir(path)?.described.bucket
}

/// The bucket of the cell in the directory at `path` on `host`, if one is there.
pub fn bucket_at_on(host: &crate::Host, path: &Path) -> anyhow::Result<Option<Arc<ObjectBucket>>> {
    bucket_url_at_on(host, path).map(|url| bucket_on(host, &url)).transpose()
}

/// [`bucket_at_on`], the storage version the bucket is at read if it wasn't yet
/// ([`bucket_loaded_on`]).
pub async fn bucket_at_async_on(
    host: &crate::Host,
    path: &Path,
) -> anyhow::Result<Option<Arc<ObjectBucket>>> {
    match bucket_url_at_on(host, path) {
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
    let (opened, making) = create_unmade_on(host, path, capacity, of, kind, None, keeping).await?;
    making.made();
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

/// Makes a new cell at `path` on `host`, which no one else opens until its maker says that it is
/// whole ([`MakingDir::made`]).
pub async fn create_unmade_on(
    host: &crate::Host,
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    bucket: Option<&str>,
    keeping: upload::Options,
) -> Result<(Opened, MakingDir), Failure> {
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
) -> Result<(Opened, MakingDir), Failure> {
    let keeping = in_copy_at(path, keeping);
    let creating = |err| Failure::local(err, format!("creating {}", path.display()));
    let making = async {
        vacant(host, path).await.map_err(creating)?;
        let url =
            bucket.map_or_else(|| bucket_for_on(host, path), |bucket| Ok(bucket.to_owned()))?;
        let bucket = bucket_formatted_on(host, &url).await?;
        // cladefs: a new cell's head is created synchronously by its first opening, in its final
        // form, already taken.
        let root = || upload::First::Root {
            owner: node_local::sim_random_u64().unwrap_or_else(rand::random),
        };
        let wanted = expected_kind.unwrap_or(cell::Kind::Disk);
        // A cell the bucket has is refused by what its head says before anything of it is made here
        // (board 14867): a stale, deleted, shredded, ephemeral, or wrong-kind one fails with no disk
        // I/O, nor any read of its state.
        let (cell, kind, first) = match of {
            CellOf::New(tenant) => (new_cell(&bucket, tenant).await?, wanted, root()),
            CellOf::Minted(cell) => (cell, wanted, root()),
            CellOf::Named(cell) => {
                let read = learn_taken(&bucket, cell, (keeping.token, Some(wanted))).await?;
                (cell, wanted, upload::First::Read(read))
            }
            CellOf::Taken(cell) => {
                let read = learn_taken(&bucket, cell, (keeping.token, expected_kind)).await?;
                let read = read.ok_or(bucket_cell::Error::NoCell)?;
                let head = read.head()?.ok_or(bucket_cell::Error::NoCell)?;
                let Some(kind) = expected_kind.or(head.kind) else {
                    return Err(bucket_cell::Error::Corrupt(format!(
                        "cell {cell}'s head names no kind"
                    ))
                    .into());
                };
                (cell, kind, upload::First::Read(Some(read)))
            }
        };
        let (rooted, taken) = (
            matches!(first, upload::First::Root { .. }),
            matches!(first, upload::First::Read(Some(_))),
        );
        let description = Description { block_size: BLOCK_SIZE, capacity, cell };
        let making = MakingDir::begin(host.local(), path, Described::kept(description, &url, kind))
            .map_err(creating)?;
        // Said before the head may be taken with it, so that a making that fails after that, or is
        // given up, ends the head it took, and no other writer's. Of two makings of the cell at
        // once, the one that made its head alone has it to end.
        let holder = next_holder();
        if rooted || (!taken && make_keys_on(host, &bucket, cell).await?) {
            making.owns(UnmadeHead::OwnedBy { holder });
        }
        let recovering = host_fs::blocking_async(|| -> Result<_, Failure> {
            making.fill(|_| Ok(()))?;
            Ok(making.recover()?)
        })
        .await?;
        // Boxed, as each opening's large futures are (board 16216).
        let opening =
            Box::pin(opened_in_bucket_on(host, recovering, keeping, bucket, first, holder));
        // Taking a cell the bucket had remains cancellable until the cell opens; a new one has its
        // head by now, or is about to, and its opening runs to completion (board 5599, board 14867).
        let opened = match taken {
            true => opening.await?,
            false => crate::caller::finish_to_end(opening).await?,
        };
        Ok((opened, making))
    };
    // Boxed (board 16379): a making's future is large, and every making of a cell, a create's or a
    // take's, is wrapped in several more.
    let made = Box::pin(making).await;
    if made.is_err() {
        clear_given_up_on(host, path).await;
    }
    made
}

/// Checks that nothing is at `path` on `host` before anything else is asked for a cell to be made
/// there, and has what was being removed there gone, if it can: `EEXIST` if something is, be it a
/// symlink that leads nowhere.
async fn vacant(host: &crate::Host, path: &Path) -> std::io::Result<()> {
    clear_given_up_on(host, path).await;
    match host_fs::aio::symlink_metadata(path).await {
        Ok(_) => Err(std::io::Error::from_raw_os_error(libc::EEXIST)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// [`finish_removal_on`], what fails said and left for a later try: nothing finds a cell there
/// meanwhile.
pub async fn clear_given_up_on(host: &crate::Host, path: &Path) {
    // Boxed (board 16379): the makings that await it are large themselves.
    if let Err(err) = Box::pin(finish_removal_on(host, path)).await {
        log::warn!("cladefs: removing {}, to be tried again: {err}", path.display());
    }
}

/// Goes on with the removal of the directory at `path` on `host`, if one is under way, to its end: of
/// a cell that was deleted, or moved away, or whose maker gave it up ([`Stage::Removing`]). The head
/// its maker made is ended first, if it did and no one took it since; then its files go. What fails is
/// left as it was, for a later call (`local_cell::Host::removals`).
pub async fn finish_removal_on(host: &crate::Host, path: &Path) -> Result<(), Failure> {
    let Some(CellDir { described, stage: Stage::Removing { owes } }) = host.local().cell_dir(path)
    else {
        return Ok(());
    };
    forget_directory_on(host, path);
    if let Some(head) = owes {
        let ending = Box::pin(end_given_up_on(host, path, &described, head));
        crate::caller::finish_to_end(ending).await?;
        host.local().head_ended(path, head);
    }
    let cleared = local_cell::clear_dir_on(host.local(), path).await;
    cleared.map_err(|err| Failure::local(err, format!("removing {}", path.display())))
}

/// Ends `head`, which the making of the cell `described` at `path` on `host`, given up, made in its
/// bucket, or may have: unless another writer has it, whose the cell is then, here only its directory
/// going.
async fn end_given_up_on(
    host: &crate::Host,
    path: &Path,
    described: &Described,
    head: UnmadeHead,
) -> Result<(), Failure> {
    let cell = described.cell;
    let bucket = bucket_of_on(host, path, described).await?;
    let holder = bucket.random_u64();
    let ended = match described.ephemeral {
        true => {
            let on = on_host(host, path);
            bucket_cell::lifecycle::delete_ephemeral(&*bucket, cell, on, holder).await
        }
        false => {
            let token = described.token.map_or_else(|| token_on(host), Ok)?;
            bucket_cell::lifecycle::delete_unmade_child(&*bucket, cell, holder, token, head).await
        }
    };
    match ended {
        Ok(_) => Ok(()),
        Err(bucket_cell::Error::Stale) => {
            log::warn!(
                "cladefs: cell {cell} at {}, given up by its maker, is another writer's: its head \
                 is left",
                path.display()
            );
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// The bucket that the cell `described`, in the directory at `path`, is kept in, on `host`.
async fn bucket_of_on(
    host: &crate::Host,
    path: &Path,
    described: &Described,
) -> Result<Arc<ObjectBucket>, Failure> {
    let url = described.bucket.as_deref();
    let url = url.ok_or_else(|| Failure::msg(format!("{} names no bucket", path.display())))?;
    let bucket = bucket_loaded_on(host, url).await;
    Ok(bucket.with_context(|| format!("opening the bucket {url}"))?)
}

#[cfg(all(any(test, feature = "testing"), not(madsim)))]
pub async fn create_unmade(
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    bucket: Option<&str>,
    keeping: upload::Options,
) -> Result<(Opened, MakingDir), Failure> {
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
        Ok(local_cell::claim_host_read_only_on(host.local(), path)?)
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
    let recovering = host_fs::blocking_async(|| -> Result<_, Failure> {
        Ok(local_cell::recover_host_on(host.local(), path)?)
    })
    .await?;
    opened_on(host, recovering, keeping, initial_head).await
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
                let mut recovering = local_cell::recover_host_on(host.local(), path)?;
                log::warn!(
                    "cladefs: dropping {}'s write-ahead log: another writer moved cell {} past it",
                    path.display(),
                    recovering.cell()
                );
                recovering.drop_wal()?;
                Ok(recovering)
            })
            .await?;
            opened_on(host, recovering, in_copy_at(path, keeping), InitialHead::None).await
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

/// The cell `recovering` recovered, opened on `host` with its uploader as `keeping` says:
/// `initial_head` is its head, if it is of its bucket instance and cell ID.
async fn opened_on(
    host: &crate::Host,
    recovering: Recovering<HostDir>,
    keeping: upload::Options,
    initial_head: InitialHead,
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
    let first = upload::First::Read(read);
    opened_in_bucket_on(host, recovering, keeping, bucket, first, next_holder()).await
}

/// The cell `recovering` recovered, opened on `host`, its head in `bucket` found as `first` says
/// (board 16305), and taken by `holder`.
async fn opened_in_bucket_on(
    host: &crate::Host,
    recovering: Recovering<HostDir>,
    keeping: upload::Options,
    bucket: Arc<ObjectBucket>,
    first: upload::First,
    holder: u64,
) -> Result<Opened, Failure> {
    let runtime = crate::bucket::runtime_on(host)?;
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
    Ok(Opened { local, bucket, uploader })
}

/// The path of the directory `recovering` is of, for what fails of it.
fn recovering_path(recovering: &Recovering<HostDir>) -> String {
    format!("cell {}'s cell directory", recovering.cell())
}

/// Forks `local`, a cell at a version, to `child` on `host`.
pub async fn fork_on(
    host: &crate::Host,
    local: &LocalCell<HostDir>,
    uploader: &Uploader<HostDir>,
    path: &Path,
    child: Child,
    prepare: impl FnOnce(&HostDir) -> anyhow::Result<()> + Send,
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

    /// Its child `cell`, in a directory of its own.
    fn described(&self, cell: CellId) -> Described {
        let description = Description { block_size: BLOCK_SIZE, capacity: self.capacity, cell };
        Described::kept(description, &self.url, self.kind)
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
    prepare: impl FnOnce(&HostDir) -> anyhow::Result<()> + Send,
    record: impl FnOnce(Child, bucket_cell::keys::Inheriting) -> F,
) -> Result<(), Error>
where
    F: std::future::Future<Output = Result<(), Failure>>,
{
    vacant(host, path).await.map_err(|err| Error::new(not_begun(path, err)))?;
    let inheriting = match source {
        ForkSource::Local(local, uploader) => {
            may_fork_into(local.description().cell, uploader, child.cell.tenant)?;
            uploader.inheriting(child).await?
        }
        ForkSource::Named(version) => version.inheriting(child).await?,
    };
    let cell = child.cell;
    let making = MakingDir::begin(host.local(), path, base.described(cell))
        .map_err(|err| Error::new(not_begun(path, err)))?;
    let forking = async {
        record(child, inheriting).await.map_err(|err| fork_failure(cell, err))?;
        // Not before: until then another cell may have its ID.
        making.owns(UnmadeHead::Untaken);
        host_fs::blocking_async(|| -> anyhow::Result<()> {
            failpoint!("fork::recorded");
            // cladefs: in a span of its own, which a fork's caller waits for: a disk that stalls
            // shows as what the fork waited for (board 16616).
            let span = bucket_cell::trace::Span::start("store.make_child");
            span.set_cell(cell);
            span.run(|| making.fill(prepare))
                .with_context(|| format!("forking to cell {cell}: making its cell directory"))?;
            failpoint!("fork::made");
            Ok(())
        })
        .await?;
        making.made();
        anyhow::Ok(())
    };
    let Err(err) = forking.await else { return Ok(()) };
    // Leave nothing half made behind: its head goes with what its parent's says of it, then its
    // directory (TASK-609).
    match source.unfork(host, child).await {
        Ok(()) => host.local().head_ended(path, UnmadeHead::Untaken),
        Err(why) => log::warn!("cladefs: leaving cell {cell}, whose fork failed: {why}"),
    }
    clear_given_up_on(host, path).await;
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
    prepare: impl FnOnce(&HostDir) -> anyhow::Result<()> + Send,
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
    base: ChildBase,
    uploader: &upload::VersionSource,
    path: &Path,
    child: Child,
    prepare: impl FnOnce(&HostDir) -> anyhow::Result<()> + Send,
) -> Result<(), Error> {
    let host = crate::ephemeral_host::host_on(host_ctx)?;
    let on = OnHost { incarnation: host.incarnation(), copy: copies::at(path) };
    vacant(host_ctx, path).await.map_err(|err| Error::new(not_begun(path, err)))?;
    let inheriting = uploader.inheriting(child).await?;
    let cell = child.cell;
    let _ephemeral_guard = crate::halt::begin_ephemeral_on(host_ctx, cell);
    let forking = async {
        let described = Described { ephemeral: true, ..base.described(cell) };
        let making = MakingDir::begin(host_ctx.local(), path, described)
            .map_err(|err| not_begun(path, err))?;
        // Before its head is there, which names this directory, as no one else's does.
        making.owns(UnmadeHead::Untaken);
        let (checkpoint, ring) = uploader
            .forked_ephemeral(child, base.kind, inheriting, on)
            .await
            .map_err(|err| fork_failure(cell, err))?;
        host_fs::blocking_async(|| -> anyhow::Result<()> {
            making
                .fill_ephemeral(&checkpoint, ring.try_encrypting()?, prepare)
                .with_context(|| format!("forking to ephemeral cell {cell}: its cell directory"))
        })
        .await?;
        making.made();
        anyhow::Ok(())
    };
    let Err(err) = forking.await else { return Ok(()) };
    log::warn!("cladefs: forking ephemeral cell {cell} at {}: {err:#}", path.display());
    clear_given_up_on(host_ctx, path).await;
    Err(Error::new(err))
}

/// The error of a fork whose directory at `path` could not be made, `err`: `EEXIST` if anything is
/// there.
fn not_begun(path: &Path, err: std::io::Error) -> anyhow::Error {
    match err.kind() {
        std::io::ErrorKind::AlreadyExists => anyhow::Error::new(err).context(Errno::EEXIST),
        _ => anyhow::Error::new(err).context(format!("creating {}", path.display())),
    }
}

/// cladefs: the ephemeral cell directory at `path` of `host`, as its cell's head names it.
pub fn on_host(host: &crate::Host, path: &Path) -> OnHost {
    let incarnation = crate::ephemeral_host::incarnation_on(host);
    OnHost { incarnation, copy: copies::at(path) }
}

/// cladefs: creates a standalone (parentless) host-local ephemeral cell of `kind` and `capacity`
/// bytes at `path` on `host`, the new cell `of` says ([`CellOf::New`] or [`CellOf::Minted`];
/// `EINVAL` for one the bucket may have: none is taken so), which no one else opens until the caller
/// says that it is whole ([`MakingDir::made`]): encrypted under a tenant-wrapped cell KEK via the
/// host's KMS, writing nothing to the bucket and holding no bucket reference or
/// `[disk].ephemeral_journal` entry.
pub async fn create_ephemeral_unmade_on(
    host: &crate::Host,
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    keeping: &upload::Options,
) -> Result<(EphemeralCell, MakingDir), Failure> {
    let creating = |err| Failure::local(err, format!("creating {}", path.display()));
    vacant(host, path).await.map_err(creating)?;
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
    let making = async {
        let description = Description { block_size: BLOCK_SIZE, capacity, cell };
        let described = Described { ephemeral: true, ..Described::kept(description, &url, kind) };
        let making = MakingDir::begin(host.local(), path, described).map_err(creating)?;
        // Before its head is there, as a fork's.
        making.owns(UnmadeHead::Untaken);
        let (checkpoint, ring, ring_hold) = upload::create_standalone_ephemeral(
            &*bucket, &runtime, cell, capacity, owner, kind, on,
        )
        .await?;
        let local = host_fs::blocking_async(|| -> anyhow::Result<LocalCell<HostDir>> {
            making.fill_ephemeral(&checkpoint, ring.try_encrypting()?, |_| Ok(())).with_context(
                || format!("creating standalone ephemeral cell {cell}: its cell directory"),
            )?;
            let opening = local_cell::EphemeralOpening {
                parent: None,
                keys: ring,
                cache: keeping.cache.clone(),
                held: keeping.held.clone(),
            };
            making.recover()?.open_ephemeral(options(), opening)
        })
        .await?;
        Ok(((Arc::new(local), bucket.clone(), ring_hold), making))
    };
    let made = making.await;
    if made.is_err() {
        clear_given_up_on(host, path).await;
    }
    made
}

/// cladefs: an ephemeral cell opened, with the bucket its head is in and the hold of its keys.
pub type EphemeralCell = (Arc<LocalCell<HostDir>>, Arc<ObjectBucket>, bucket_cell::keys::RingHold);

/// cladefs: creates a standalone (parentless) host-local ephemeral cell at `path` on `host`, as
/// [`create_ephemeral_unmade_on`] does, whole.
pub async fn create_ephemeral_on(
    host: &crate::Host,
    path: &Path,
    capacity: u64,
    of: CellOf,
    kind: cell::Kind,
    keeping: &upload::Options,
) -> Result<EphemeralCell, Failure> {
    let (cell, making) =
        create_ephemeral_unmade_on(host, path, capacity, of, kind, keeping).await?;
    making.made();
    Ok(cell)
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
        Ok(local_cell::recover_host_on(host.local(), path)?)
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

/// cladefs: whether the cell in the directory at `path` on `host` is an ephemeral one (doc-25,
/// TASK-698.3): where no cell is, none is, which what opens it next says its own way.
pub fn is_ephemeral(host: &crate::Host, path: &Path) -> bool {
    host.local().cell_at(path).is_some_and(|cell| cell.ephemeral)
}

/// The error of a fork to `cell`, whose ID another cell has in the bucket.
fn taken(cell: CellId) -> anyhow::Error {
    let refused = format!("forking to cell {cell}: another cell has its ID");
    anyhow::Error::new(Errno::EEXIST).context(refused)
}

/// Ends the head in `bucket` of the ephemeral cell `cell`, whose directory on `host` is at `path`:
/// `EBUSY` if the head says that it is another host's, or on its way there, or a persistent cell's.
pub(crate) async fn end_ephemeral(
    host: &crate::Host,
    path: &Path,
    bucket: &ObjectBucket,
    cell: CellId,
) -> Result<(), Failure> {
    let holder = bucket_cell::Bucket::random_u64(bucket);
    let ending =
        bucket_cell::lifecycle::delete_ephemeral(bucket, cell, on_host(host, path), holder);
    match ending.await {
        Ok(_) => Ok(()),
        Err(bucket_cell::Error::Stale) => {
            Err(Failure::Local(Arc::new(anyhow::Error::new(Errno::EBUSY).context(format!(
                "ephemeral cell {cell} at {} is migrating, owned elsewhere, or persistent",
                path.display()
            )))))
        }
        Err(err) => Err(err.into()),
    }
}

/// Deletes the cell at `path` on `host`, which nothing has open, and its branch in its bucket, as
/// the writer of its placement, or of `token` if it was never placed: then no cell is there, and its
/// files go, now or at a later try ([`finish_removal_on`]). `ENOENT` if no cell is there, or one that
/// is being made still; `EBUSY` while it is open. What fails in the bucket changes nothing here.
pub async fn delete_on(
    host: &crate::Host,
    path: &Path,
    token: impl Fn() -> Result<u64, Failure>,
) -> Result<(), Error> {
    removed_on(host, path, async |described| {
        // A directory of a cell at a version is the host's alone: the cell is not its to delete.
        if described.version.is_some() {
            return Ok(());
        }
        let bucket = crate::caller::until_gone(bucket_of_on(host, path, &described));
        let bucket = bucket.await.ok_or(Failure::Cancelled)??;
        if described.ephemeral {
            return end_ephemeral(host, path, &bucket, described.cell).await;
        }
        let token = described.token.map_or_else(&token, Ok)?;
        upload::delete_cell(&*bucket, described.cell, token).await
    })
    .await
}

/// Has the cell at `path` on `host`, which nothing has open, be there no more, as [`delete_on`] does,
/// its branch in its bucket left as it is.
pub async fn drop_on(host: &crate::Host, path: &Path) -> Result<(), Error> {
    removed_on(host, path, async |_| Ok(())).await
}

/// Deletes the cell at `path` on `host`, once `elsewhere` deleted it where else it is kept.
async fn removed_on(
    host: &crate::Host,
    path: &Path,
    elsewhere: impl AsyncFnOnce(Described) -> Result<(), Failure>,
) -> Result<(), Error> {
    let deleting = async |described: Described| -> anyhow::Result<()> {
        failpoint!("delete::elsewhere");
        Ok(elsewhere(described).await?)
    };
    let deleted = local_cell::delete_host_on(host.local(), path, deleting).await;
    let deleted = deleted.map_err(map_delete_host_err)?;
    forget_directory_on(host, path);
    // Reclaim what is free now. No caller needs the reclaimed count.
    let _ = host.cache().evict_owned_cell(deleted.cell, None);
    Ok(())
}

fn map_delete_host_err(err: anyhow::Error) -> Error {
    // Its errno, if deleting the cell elsewhere failed with one: `ESTALE` for a cell a later
    // placement holds, or `EBUSY` for a cell whose bucket head is persistent (board 15065); or
    // `EBUSY` for one that is open.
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
        None if err.chain().any(|cause| {
            let io = cause.downcast_ref::<std::io::Error>();
            io.is_some_and(|io| io.kind() == std::io::ErrorKind::WouldBlock)
        }) =>
        {
            Error::new(err.context(Errno::EBUSY))
        }
        None => Error::new(err),
    }
}

#[cfg(all(test, not(madsim)))]
pub async fn delete(path: &Path, token: impl Fn() -> Result<u64, Failure>) -> Result<(), Error> {
    delete_on(crate::Host::process(), path, token).await
}
