// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the bucket KMS (doc-16, The bucket KMS; TASK-411.27): each tenant's KEK kept in the
//! bucket itself, at `tenants/<tenant>/kek` ([`layout::kek`]), wrapped by a master key the host is
//! given in its environment (`CLADEFS_MASTER_KEY`, `CLADEFS_MASTER_KEY_FILE`;
//! `extent_keys::kms::master`). What the objects and keys hold is `extent_keys::kms::bucket`'s;
//! here is where they are kept, and how hosts agree on them.
//!
//! - **Made on a tenant's first wrap** ([`BucketKms`]): no setup a tenant. A host finding no KEK
//!   object makes a random KEK and creates its object, create-only; hosts racing to make one all
//!   take the one that landed, a create finding another's object there using it, its own KEK
//!   dropped unused. Every tenant is so encrypted.
//! - **Shredding a tenant** ([`destroy`]) replaces its KEK object by a tombstone: every key wrapped
//!   under its KEK unwraps no more, and the tenant reads as destroyed, never made a KEK again, on
//!   every host. Only as strong as the bucket keeps no older version of the object, as for a cell
//!   shredded (doc-16, Shredding). A KEK object deleted outright, not by [`destroy`], loses what
//!   its KEK wrapped as shredding does, its keys refused as another KEK's; the tenant's next wrap
//!   makes it a new KEK, never a cell in the clear (TASK-411.28: no cell is; the encrypted marker
//!   that refused such a tenant, TASK-411.19, went). But a host's cells made after from KEKs it
//!   pooled, or wrapped under the old KEK it held, are under the old KEK, and lost with it at
//!   their next taking, what was written to them too (TASK-411.29).
//! - **Rotating the master keys** ([`rotate`]): a host given several unwraps under any of them and
//!   makes KEK objects under the first, the newest; [`rotate`] rewraps every tenant's KEK object
//!   under it, each by a conditional update, after which the older keys are no longer needed. The
//!   KEKs themselves stay, and every key they wrapped with them.
//! - **What a host keeps:** each tenant's KEK unwrapped, zeroed when dropped, read from the bucket
//!   again once [`FRESH_FOR`] old, so that a tenant shredded on another host is refused here within
//!   that time even if this host is not told; dropped at once by `Kms::forget`, which a host told
//!   the tenant's keys are revoked or destroyed calls (`keys::CachingKms::revoked`).
//! - **Which KMS a host uses** ([`from_env`]): `CLADEFS_KMS`'s if it names one; else, given a
//!   master key, this one, over the host's bucket; else none, which every process opening cells
//!   refuses to start with, naming both (TASK-411.28: every cell is encrypted).

use crate::bucket::{self, Bucket, Created, Updated};
use crate::head;
use crate::identity::{self, NAMED};
use crate::keys::{KmsKey, Kmses, Unfound};
use crate::layout::{self, CellId};
use crate::object_bucket::ObjectBucket;
use extent_keys::kms::bucket::{self as formats, KekObject, TenantKek};
use extent_keys::kms::master::{MASTER_KEY_FILE_VAR, MASTER_KEY_VAR, MasterKeyId, MasterKeys};
use extent_keys::kms::{self, Error, Kms, Origin, Trust, Vars};
use extent_keys::{Secret, Unauthentic, Wrapped};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The variable naming a host's KMS by its URL (`extent_keys::kms::from_url`), which [`from_env`]
/// takes over a master key.
pub use extent_keys::kms::KMS_VAR;

/// How long a host uses a tenant's KEK as it last read it before reading its object again: so
/// that a tenant shredded elsewhere is refused here within it, told or not, and the bucket is
/// asked once a tenant that long at most however many cells' KEKs the host wraps and unwraps.
pub const FRESH_FOR: Duration = Duration::from_secs(60);

/// Shared master-key cell and its sealing fence (board 10466, hotbed review 117): every
/// [`BucketKms`] on a host naming the same master-key file shares both, so a reload removing a
/// master key fences sealing across every existing and lazily-opened bucket sharing that file.
struct SharedKeys {
    /// Its master keys: as given, or as a reload gave them since ([`HostKmses::reload`],
    /// board 8487).
    keys: Mutex<Arc<MasterKeys>>,
    /// Held shared by each KEK object's making, from its master key taken until its create is
    /// answered, and whole by a reload removing master keys from its checks until its keys are
    /// in use ([`BucketKms::fenced`]): so that no object sealed under a key removed lands unseen
    /// by the check (board 8487, hotbed review 79, hotbed review 117).
    sealing: Arc<tokio::sync::RwLock<()>>,
}

impl SharedKeys {
    fn new(keys: MasterKeys) -> Arc<Self> {
        Arc::new(Self { keys: Mutex::new(Arc::new(keys)), sealing: Arc::default() })
    }
}

/// A KMS over a bucket: tenants' KEKs kept in it, each wrapped by a master key (see the module).
pub struct BucketKms<B> {
    bucket: Arc<B>,
    shared: Arc<SharedKeys>,
    held: Mutex<HeldKeks>,
    fresh_for: Duration,
    /// The identity of its bucket (TASK-633.6), which the keys it wraps name, once read: 0 for a
    /// bucket of none, its keys bound to no bucket.
    identity: Mutex<Option<u64>>,
}

#[derive(Default)]
struct HeldKeks {
    tenants: HashMap<u64, Held>,
    /// Advanced by every forget, under the same lock that publishes reads, even if no KEK was
    /// held: what a read begun at one generation compares a forget of its tenant's with.
    generation: u64,
    /// The generation each tenant was last forgotten at, while reads are in flight: a read of a
    /// tenant forgotten since it began publishes nothing, and fails; a forget of another tenant
    /// fails no read (board 14742, its host forgetting tenants often). Emptied whenever no read
    /// is in flight, which bounds it.
    forgotten: HashMap<u64, u64>,
    /// The reads in flight ([`Reading`]).
    reading: usize,
}

/// A KEK read in flight, counted in its [`HeldKeks`] while it is: dropped, done or cancelled.
struct Reading<'a>(&'a Mutex<HeldKeks>);

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        let mut held = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        held.reading -= 1;
        if held.reading == 0 {
            held.forgotten.clear();
        }
    }
}

/// A tenant's KEK as a host read it.
struct Held {
    kek: Arc<TenantKek>,
    read: Instant,
}

impl<B: Bucket> BucketKms<B> {
    /// The KMS keeping tenants' KEKs in `bucket`, under `keys`, the newest first.
    pub fn new(bucket: Arc<B>, keys: MasterKeys) -> Self {
        Self::with_shared_keys(bucket, SharedKeys::new(keys))
    }

    /// cladefs: the same, sharing `shared` (master keys and sealing fence) with other bucket
    /// KMSes on the same host naming the same master-key file (board 10466, hotbed review 117).
    fn with_shared_keys(bucket: Arc<B>, shared: Arc<SharedKeys>) -> Self {
        Self {
            bucket,
            shared,
            held: Mutex::default(),
            fresh_for: FRESH_FOR,
            identity: Mutex::default(),
        }
    }

    /// Its shared master-key and fence cell (board 10466, hotbed review 117).
    fn shared_keys(&self) -> Arc<SharedKeys> {
        self.shared.clone()
    }

    /// Has it take `identity` as its bucket's, known from elsewhere (the registry of buckets).
    pub fn identify(&self, identity: u64) {
        *self.identity.lock().unwrap() = Some(identity);
    }

    /// The identity of its bucket, which the keys it wraps name, read once (or again if `afresh`):
    /// 0 for a bucket of none.
    async fn identity(&self, tenant: u64, afresh: bool) -> Result<u64, Error> {
        if let Some(identity) = *self.identity.lock().unwrap()
            && !afresh
        {
            return Ok(identity);
        }
        let read = crate::identity::get(&*self.bucket).await.map_err(|err| Error::Io {
            tenant,
            source: std::io::Error::other(format!("the bucket's identity: {err}")),
        })?;
        let identity = read.map_or(0, |identity| identity.id);
        *self.identity.lock().unwrap() = Some(identity);
        Ok(identity)
    }

    /// The same, reading a tenant's KEK object again once it is `fresh_for` old: tests'.
    pub fn fresh_for(self, fresh_for: Duration) -> Self {
        Self { fresh_for, ..self }
    }

    /// The bucket it keeps tenants' KEKs in.
    pub fn bucket(&self) -> &Arc<B> {
        &self.bucket
    }

    /// Its master keys, as now.
    pub fn keys(&self) -> Arc<MasterKeys> {
        self.shared.keys.lock().unwrap().clone()
    }

    /// cladefs: has it use `keys` from its next KEK object on (board 8487): its KEKs held stay, as
    /// they are the same whatever key wraps their objects.
    fn set_keys(&self, keys: Arc<MasterKeys>) {
        *self.shared.keys.lock().unwrap() = keys;
    }

    /// cladefs: refuses removing `removed`, of its master keys, its bucket numbered `number`, while
    /// a KEK object in it is under one (its tenant would open no cell here once its KEK was read
    /// again). Caller holds `self.shared.sealing` exclusively so no KEK object is made under a
    /// removed key concurrently across any bucket sharing `self.shared` (hotbed review 117).
    async fn check_unsealed(&self, number: u16, removed: &[MasterKeyId]) -> Result<(), Unreloaded> {
        let name = format!("bucket {number}");
        match sealed_under(&*self.bucket, removed, &name).await? {
            None => Ok(()),
            Some((tenant, id)) => Err(Unreloaded::InUse(format!(
                "{name}: tenant {tenant}'s KEK object is under master key {id}: rotate them under \
                 another first (cladefs-gc --rotate-master-key), then remove it"
            ))),
        }
    }

    /// Shreds `tenant` ([`destroy`]), and forgets its KEK here.
    pub async fn destroy(&self, tenant: u64) -> Result<Destroyed, bucket::Refused> {
        let destroyed = destroy(&*self.bucket, tenant).await;
        self.forget(tenant);
        destroyed
    }

    /// `tenant`'s KEK: as held, if fresh; else read from its object, or, if it has none and
    /// `make`, made. Refused if the object is a tombstone, or missing and not to be made: the
    /// tenant is destroyed.
    async fn kek(&self, tenant: u64, make: bool) -> Result<Arc<TenantKek>, Error> {
        let (read, generation, _reading) = {
            let mut held = self.held.lock().unwrap();
            if let Some(kept) = held.tenants.get(&tenant)
                && kept.read.elapsed() < self.fresh_for
            {
                return Ok(kept.kek.clone());
            }
            held.reading += 1;
            (Instant::now(), held.generation, Reading(&self.held))
        };
        let kek = self.read(tenant, make).await;
        let mut held = self.held.lock().unwrap();
        if held.forgotten.get(&tenant).is_some_and(|&forgotten| forgotten > generation) {
            return Err(Error::Io {
                tenant,
                source: std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "the bucket KMS cache was invalidated during a KEK read",
                ),
            });
        }
        match &kek {
            Ok(kek) => held.tenants.insert(tenant, Held { kek: kek.clone(), read }),
            // Unread: none held, so that the next asks again; the error is the caller's.
            Err(_) => held.tenants.remove(&tenant),
        };
        kek
    }

    /// `tenant`'s KEK, read from its object; or, none there and `make`, made, create-only. A create
    /// finding another host's object there takes that.
    async fn read(&self, tenant: u64, make: bool) -> Result<Arc<TenantKek>, Error> {
        let key = layout::kek(tenant);
        let refused = |refused| refused_kms(tenant, refused);
        if let Some(object) = bucket::get(&*self.bucket, &key).await.map_err(refused)? {
            return self.opened(tenant, &object.bytes);
        }
        // A key wrapped under a KEK names one that was there: deleted since, by someone other than
        // `destroy`.
        if !make {
            return Err(Error::Destroyed { tenant });
        }
        check_writable(&*self.bucket, &key).await.map_err(refused)?;
        let kek = TenantKek::random();
        // Held until its create is answered: no reload removes its key meanwhile.
        let _sealing = self.shared.sealing.read().await;
        let keys = self.keys();
        let newest = keys.newest();
        let sealed = KekObject::seal(newest, tenant, &kek);
        match bucket::create(&*self.bucket, &key, sealed).await.map_err(refused)? {
            Created::Created(_) => {
                log::info!(
                    "cladefs: tenant {tenant}: its KEK made, {key}, under master key {}",
                    newest.id()
                );
                Ok(Arc::new(kek))
            }
            Created::Exists(object) => self.opened(tenant, &object.bytes),
        }
    }

    /// The KEK of `bytes`, `tenant`'s KEK object, unwrapped by one of its master keys.
    fn opened(&self, tenant: u64, bytes: &[u8]) -> Result<Arc<TenantKek>, Error> {
        KekObject::decode(tenant, bytes)?.open(&self.keys()).map(Arc::new)
    }
}

impl<B: Bucket> Kms for BucketKms<B> {
    async fn wrap(&self, tenant: u64, key: &Secret) -> Result<Wrapped, Error> {
        let identity = self.identity(tenant, false).await?;
        let kek = self.kek(tenant, true).await?;
        Ok(formats::wrap(tenant, identity, &kek, key))
    }

    async fn unwrap(&self, tenant: u64, wrapped: &Wrapped) -> Result<Secret, Error> {
        let unauthentic = |source| Error::Unauthentic { tenant, source };
        let (of, kept_in, id) = formats::kek_of(wrapped).map_err(unauthentic)?;
        if of != tenant {
            return Err(unauthentic(Unauthentic("a wrapped key, wrapped for another tenant")));
        }
        // Another bucket's key says nothing of the tenant's KEK here: never read as destroyed. A
        // key bound to no bucket (0) was wrapped before its bucket had an identity.
        let mut identity = self.identity(tenant, false).await?;
        if kept_in != 0 && kept_in != identity && identity == 0 {
            // Given one since, perhaps.
            identity = self.identity(tenant, true).await?;
        }
        if kept_in != 0 && kept_in != identity {
            return Err(Error::Elsewhere { tenant, bucket: kept_in });
        }
        let identity = kept_in;
        let mut kek = self.kek(tenant, false).await?;
        if kek.id != id {
            // Held from before its object changed, perhaps: read it again.
            self.forget(tenant);
            kek = self.kek(tenant, false).await?;
        }
        formats::unwrap(tenant, identity, &kek, wrapped).map_err(unauthentic)
    }

    fn forget(&self, tenant: u64) {
        let mut held = self.held.lock().unwrap();
        held.generation += 1;
        let generation = held.generation;
        if held.reading > 0 {
            held.forgotten.insert(tenant, generation);
        }
        held.tenants.remove(&tenant);
    }

    fn prewrap(&self) -> bool {
        false
    }
}

/// cladefs: what the KMS answers when the bucket refuses `tenant`'s KEK object's request for good
/// (board 5861): the KMS failed, as it does when out of reach, saying why, never a revocation.
fn refused_kms(tenant: u64, refused: bucket::Refused) -> Error {
    let kind = match refused.refusal {
        bucket::Refusal::Denied => std::io::ErrorKind::PermissionDenied,
        bucket::Refusal::Request => std::io::ErrorKind::InvalidInput,
        bucket::Refusal::Unreadable => std::io::ErrorKind::InvalidData,
        bucket::Refusal::Gated(_) => std::io::ErrorKind::Unsupported,
    };
    Error::Io { tenant, source: std::io::Error::new(kind, refused) }
}

/// Checks, before a bucket-KMS write of `key`, that this build writes `bucket` at its storage
/// version ([`crate::gates::check_writable_or_reread`]): a bucket ratcheted since it was opened is
/// written with no restart (review 1457 #6289).
async fn check_writable(bucket: &impl Bucket, key: &str) -> Result<(), bucket::Refused> {
    use crate::Error::{Gates, Refused};
    let refuse = |refusal| Err(bucket::Refused::of(key, refusal));
    match crate::gates::check_writable_or_reread(bucket).await {
        Ok(()) => Ok(()),
        Err(Gates(error)) => refuse(bucket::Refusal::Gated(error)),
        Err(Refused(refused)) => Err(refused),
        // Its metadata unread this time: refused by its version as last read, which this build
        // doesn't write, or it had not been read again. The next write reads it again.
        Err(err) => {
            log::warn!("bucket: reading its metadata again, for {key}: {err}");
            match bucket.ratchet().check_writable() {
                Ok(_) => Ok(()),
                Err(error) => refuse(bucket::Refusal::Gated(error)),
            }
        }
    }
}

/// What [`destroy`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destroyed {
    /// It put the tombstone there: the tenant's KEK is destroyed, or, had it none, never made.
    Now,
    /// One was there already.
    Already,
}

/// Shreds `tenant` in `bucket` (doc-16, Shredding): its KEK object replaced by a tombstone, by a
/// conditional update, or created one if it has none, so that it is never made a KEK. Needs no
/// master key. Every host reading it from then on refuses the tenant as destroyed: those holding
/// its KEK within [`FRESH_FOR`], or at once once told (`ForgetTenantKeys`). Only as strong as the
/// bucket keeps no older version of the object: with versioning on, a lifecycle rule must expire
/// non-current versions of `tenants/<tenant>/kek`. cladefs: refused by the bucket, [`bucket::Refused`]
/// (board 5861).
pub async fn destroy(bucket: &impl Bucket, tenant: u64) -> Result<Destroyed, bucket::Refused> {
    let key = layout::kek(tenant);
    check_writable(bucket, &key).await?;
    loop {
        let Some(object) = bucket::get(bucket, &key).await? else {
            match bucket::create(bucket, &key, KekObject::tombstone(tenant)).await? {
                Created::Created(_) => return Ok(Destroyed::Now),
                Created::Exists(_) => continue,
            }
        };
        // A KEK object, or bytes that are none: a tombstone in their place all the same.
        if let Ok(KekObject::Tombstone { .. }) = KekObject::decode(tenant, &object.bytes) {
            return Ok(Destroyed::Already);
        }
        let tombstone = KekObject::tombstone(tenant);
        match bucket::update(bucket, &key, tombstone, &object.meta.version).await? {
            Updated::Updated(_) => return Ok(Destroyed::Now),
            Updated::Changed => {}
        }
    }
}

/// cladefs: shreds `tenant` in `home`, needing **no master key**: replaces `tenants/<tenant>/kek`
/// with a tombstone when the bucket uses a bucket KMS, records a named external KMS in
/// [`Shredded::named`] without opening it, and publishes [`crate::events::Publish::TenantShredded`]
/// to `events` so every extent daemon halts open cells and `cladefs-gc` reaps the tenant's cells.
pub async fn shred_bucket(
    home: &ObjectBucket,
    vars: &Vars,
    tenant: u64,
    wait: Duration,
) -> Shredded {
    shred_bucket_inner(home, None, vars, tenant, wait).await
}

/// Selects the named external KMS URL for a bucket given its optional registry `entry` and `vars`,
/// returning `Ok(Some((url, recorded_in_registry)))` for an external KMS, `Ok(None)` for a
/// bucket-local `BucketKms`, or `Err(why)` on conflicting registry metadata (board 15296, review
/// 272 #1519).
fn select_named_kms<'a>(
    entry: Option<&'a identity::Entry>,
    vars: &'a Vars,
) -> Result<Option<(&'a str, bool)>, String> {
    if let Some(entry) = entry {
        match (entry.details.kms.as_deref(), entry.details.master_key_id.as_deref()) {
            (Some(url), Some(master)) => {
                return Err(format!(
                    "bucket {} registry entry sets both kms ({url}) and master_key_id ({master})",
                    entry.number
                ));
            }
            (Some(recorded_url), None) => {
                if let Some(host_url) = vars.get(KMS_VAR)
                    && kms::portable_url(host_url) == kms::portable_url(recorded_url)
                {
                    return Ok(Some((host_url, false)));
                }
                return Ok(Some((recorded_url, true)));
            }
            (None, Some(_)) => return Ok(None),
            (None, None) => {}
        }
    }
    Ok(vars.get(KMS_VAR).map(|url| (url, false)))
}

/// Shared keyless single-bucket shredding core used by both [`shred_bucket`] and
/// [`HostKmses::shred`]. When `own_override` is `Some`, it overrides the home bucket's KMS kind.
async fn shred_bucket_inner(
    home: &ObjectBucket,
    own_override: Option<Option<&str>>,
    vars: &Vars,
    tenant: u64,
    wait: Duration,
) -> Shredded {
    let mut shredded = Shredded::default();
    let found = identity::get(home).await;
    let home_registry = identity::registry_once(home).await;
    if let Err(err) = &home_registry {
        shredded.failed.push((identity::ROOT, format!("the registry: {err}")));
    }
    let own = match (found, &home_registry) {
        (Ok(Some(found)), _) => Ok(Some(found.number)),
        (Err(why), _) => Err(format!("the host's bucket's identity: {why}")),
        (Ok(None), Err(err)) => {
            Err(format!("the host's bucket's identity: none, its registry unread ({err})"))
        }
        (Ok(None), Ok(None)) => Ok(None),
        (Ok(None), Ok(Some(registry))) => match identity::formatting(registry) {
            Some(entry) => Ok(Some(entry.number)),
            None => match identity::get(home).await {
                Ok(Some(found)) => Ok(Some(found.number)),
                Ok(None) => Err(format!(
                    "the host's bucket's identity: none, its registry recording {} buckets",
                    registry.buckets.len()
                )),
                Err(why) => Err(format!("the host's bucket's identity: {why}")),
            },
        },
    };
    let (own, home_known) = match own {
        Ok(own) => (own, home_registry.is_ok()),
        Err(why) => {
            shredded.failed.push((NAMED, why));
            (None, false)
        }
    };
    let own_num = own.unwrap_or(NAMED);
    let own_entry = match (own, &home_registry) {
        (Some(n), Ok(Some(registry))) => registry.bucket(n),
        // Registry read errors were already recorded in `shredded.failed` above and set `home_known = false`.
        _ => None,
    };
    let own_selected = match own_override {
        Some(named) => Ok(named.map(str::to_owned)),
        None => select_named_kms(own_entry, vars).map(|opt| opt.map(|(u, _)| u.to_owned())),
    };
    let home_ready = match own_selected {
        _ if !home_known => false,
        Err(why) => {
            shredded.failed.push((own_num, why));
            false
        }
        Ok(Some(url)) => {
            shredded.named.push((own_num, url));
            false
        }
        Ok(None) => match crate::gates::load_for_writer(home).await {
            Ok(_) => true,
            Err(err) => {
                shredded.failed.push((own_num, format!("its metadata: {err}")));
                false
            }
        },
    };

    if home_ready {
        match crate::gates::ensure_formatted(home).await {
            Ok(_) => shredded.destroying(own_num, destroy(home, tenant).await),
            Err(err) => shredded.failed.push((own_num, format!("its metadata: {err}"))),
        }
    }

    if !shredded.destroyed.is_empty() {
        let publish = async {
            crate::events::publish(home, crate::events::Publish::TenantShredded(tenant))
                .await
                .map(drop)
                .map_err(|err| format!("publishing events: {err}"))
        };
        match tokio::time::timeout(wait, publish).await {
            Ok(Ok(())) => {}
            Ok(Err(why)) => shredded.failed.push((identity::ROOT, why)),
            // Timeout Elapsed error: recorded in `shredded.failed` so the caller knows to retry.
            Err(_elapsed) => {
                shredded.failed.push((identity::ROOT, format!("events: no answer within {wait:?}")))
            }
        }
    }

    shredded
}

/// What [`rotate`] did, tenant by tenant.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rotated {
    /// KEK objects it rewrapped under the newest master key.
    pub rewrapped: usize,
    /// KEK objects under it already.
    pub newest: usize,
    /// Tombstones: tenants shredded.
    pub destroyed: usize,
    /// KEK objects it could not open, each refusal naming its tenant: under a master key none of
    /// those given, or not KEK objects. Left as they are.
    pub refused: Vec<String>,
}

/// Rewraps every tenant's KEK object in `bucket` under the newest of `keys` (doc-16, The bucket
/// KMS): each one under an older key, one of `keys`, by a conditional update, read again and done
/// again if another changed it meanwhile. The KEKs stay as they are. Once done, refusing none,
/// hosts need the newest key alone: the others may be dropped from `CLADEFS_MASTER_KEY`, once the
/// registry of buckets records it too ([`rotate_recorded`], which hosts of other buckets go by,
/// board 8483). Tenants
/// are listed a page at a time; done again, it rewraps nothing more. cladefs: refused by the bucket,
/// [`bucket::Refused`] (board 5861), what it rewrapped before rewrapped.
pub async fn rotate<B: Bucket>(bucket: &B, keys: &MasterKeys) -> Result<Rotated, bucket::Refused> {
    check_writable(bucket, layout::TENANTS).await?;
    let mut rotated = Rotated::default();
    let mut tenants = std::pin::pin!(bucket::prefixes(bucket, layout::TENANTS.to_owned()));
    while let Some(prefix) = tenants.next().await {
        let prefix = prefix?;
        let Some(tenant) = layout::tenant_of_prefix(&prefix) else { continue };
        let key = layout::kek(tenant);
        loop {
            let Some(object) = bucket::get(bucket, &key).await? else { break };
            let resealed = KekObject::decode(tenant, &object.bytes)
                .and_then(|kek| Ok((kek.resealed(keys)?, kek)));
            match resealed {
                Err(error) => rotated.refused.push(error.to_string()),
                Ok((None, KekObject::Tombstone { .. })) => rotated.destroyed += 1,
                Ok((None, KekObject::Kek { .. })) => rotated.newest += 1,
                Ok((Some(bytes), _)) => {
                    match bucket::update(bucket, &key, bytes, &object.meta.version).await? {
                        Updated::Updated(_) => rotated.rewrapped += 1,
                        Updated::Changed => continue,
                    }
                }
            }
            break;
        }
    }
    Ok(rotated)
}

/// cladefs: what [`rotate_recorded`] made of the bucket's registry (board 8483).
#[derive(Debug, PartialEq, Eq)]
pub enum Recorded {
    /// The rotation refused a KEK object: nothing recorded, the older master keys still needed.
    Refused,
    /// The bucket is in no registry, never formatted, or its entry records no master key: none to
    /// record.
    Unrecorded,
    /// Its entry in the bucket's registry records the newest master key.
    Recorded,
}

/// cladefs: [`rotate`] of `bucket` under `keys`; then, refusing none, the newest of `keys` is
/// recorded as the master key of its tenants' KEKs in the bucket's registry
/// ([`identity::record_master_key`], board 8483). An entry recording no master key records none
/// still.
pub async fn rotate_recorded<B: Bucket>(
    bucket: &B,
    keys: &MasterKeys,
) -> Result<(Rotated, Recorded), String> {
    let rotated = rotate(bucket, keys).await.map_err(|err| err.to_string())?;
    if !rotated.refused.is_empty() {
        return Ok((rotated, Recorded::Refused));
    }
    let registry = |err: crate::Error| format!("the registry of buckets: {err}");
    let newest = keys.newest().id().to_string();
    match identity::record_master_key(bucket, &newest).await.map_err(registry)? {
        Some(_) => Ok((rotated, Recorded::Recorded)),
        None => Ok((rotated, Recorded::Unrecorded)),
    }
}

/// A host's KMS, as [`from_env`] chose it.
pub enum HostKms<B> {
    /// The one `CLADEFS_KMS` names, by its URL.
    Named(String, kms::Shared),
    /// The bucket KMS, over the host's bucket.
    Bucket(Arc<BucketKms<B>>),
}

impl<B: Bucket> HostKms<B> {
    /// It, as a host holds any KMS.
    pub fn shared(&self) -> kms::Shared {
        match self {
            Self::Named(_, kms) => kms.clone(),
            Self::Bucket(kms) => kms.clone(),
        }
    }

    /// The bucket KMS, if it is that.
    pub fn bucket(&self) -> Option<&Arc<BucketKms<B>>> {
        match self {
            Self::Named(..) => None,
            Self::Bucket(kms) => Some(kms),
        }
    }

    /// Verifies this already-selected host KMS against a formatted home bucket's registry entry
    /// (review 424 #2635, #2639).
    pub fn verify_home_entry(&self, entry: &identity::Entry) -> Result<(), String> {
        match (entry.details.kms.as_deref(), entry.details.master_key_id.as_deref()) {
            (Some(url), Some(master)) => Err(format!(
                "bucket {} registry entry sets both kms ({url}) and master_key_id ({master})",
                entry.number
            )),
            (Some(recorded_kms), None) => match self {
                Self::Named(host_kms, _) => {
                    if kms::portable_url(host_kms) != kms::portable_url(recorded_kms) {
                        Err(format!(
                            "home bucket {} pins KMS {recorded_kms:?}, but host configured \
                             {host_kms:?}",
                            entry.number
                        ))
                    } else {
                        Ok(())
                    }
                }
                Self::Bucket(_) => Err(format!(
                    "home bucket {} pins external KMS {recorded_kms:?}, but host configured \
                     bucket KMS (master key)",
                    entry.number
                )),
            },
            (None, Some(recorded_master)) => match self {
                Self::Named(host_kms, _) => Err(format!(
                    "home bucket {} pins bucket KMS master key {recorded_master:?}, but host \
                     configured external KMS {host_kms:?}",
                    entry.number
                )),
                Self::Bucket(bk) => {
                    let keys = bk.keys();
                    if keys.ids().iter().any(|held| held.to_string() == recorded_master) {
                        Ok(())
                    } else {
                        Err(format!(
                            "home bucket {} pins master key {recorded_master}, which this host has \
                             not (it has {})",
                            entry.number,
                            keys.named_ids()
                        ))
                    }
                }
            },
            (None, None) => Ok(()),
        }
    }
}

/// Why a host has no KMS ([`from_env`]): neither variable gives one. Every cell is encrypted
/// (TASK-411.28), so a process that opens cells refuses to start so, saying this.
pub fn no_kms() -> String {
    format!(
        "no KMS: {KMS_VAR} names none, and neither {MASTER_KEY_VAR} nor {MASTER_KEY_FILE_VAR} \
         gives a master key; every cell is encrypted (doc-16): set {KMS_VAR} to a KMS's URL, or \
         {MASTER_KEY_VAR} to a master key (openssl rand -hex 32) to keep tenants' KEKs in the \
         bucket"
    )
}

/// The KMS a host's environment chooses, the one place every process that opens cells asks
/// (cladefsd, cladefsctl, the cladefs CLI's mounts through `cladefs::bucket::kms`;
/// `cladefs-gc-fill`): the KMS [`KMS_VAR`] names, if it names one; else, given master keys
/// (`CLADEFS_MASTER_KEY` or `CLADEFS_MASTER_KEY_FILE`), the bucket KMS over `bucket()`, the host's
/// bucket; else refused ([`no_kms`]), as every cell is encrypted (TASK-411.28). A KMS named, or
/// master keys given, that can't be had is refused, saying why, never what a key holds.
pub fn from_env<B: Bucket>(
    bucket: impl FnOnce() -> Result<Arc<B>, String>,
) -> Result<HostKms<B>, String> {
    from_vars(&Vars::from_env()?, bucket)
}

/// cladefs: selects and validates the host's home-bucket KMS against the bucket's registry entry
/// (if the bucket is formatted and pins `kms` or `master_key_id`, board 15645):
///
/// - Registry pins `kms`:
///   - Host sets a different `[kms].url` -> refused.
///   - Host sets matching `[kms].url` -> opens under [`Origin::Host`].
///   - Host configures bucket KMS (master key) instead -> refused.
///   - Host sets neither -> derives the KMS from the bucket registry under [`Origin::Recorded`]
///     validated against the host's [`Trust`] allowlists.
/// - Registry pins `master_key_id`:
///   - Host sets `[kms].url` -> refused.
///   - Host's master keys do not contain that ID -> refused.
///   - Otherwise opens [`HostKms::Bucket`] over the home bucket.
/// - Registry sets both `kms` and `master_key_id` -> refused (conflicting metadata).
/// - Registry is absent or pins neither -> falls back to [`from_vars`].
pub fn for_home_bucket<B: Bucket>(
    entry: Option<&identity::Entry>,
    vars: &Vars,
    bucket: impl FnOnce() -> Result<Arc<B>, String>,
) -> Result<HostKms<B>, String> {
    let Some(entry) = entry else {
        return from_vars(vars, bucket);
    };
    match (entry.details.kms.as_deref(), entry.details.master_key_id.as_deref()) {
        (Some(url), Some(master)) => Err(format!(
            "bucket {} registry entry sets both kms ({url}) and master_key_id ({master})",
            entry.number
        )),
        (Some(recorded_kms), None) => {
            if let Some(host_kms) = vars.get(KMS_VAR) {
                if kms::portable_url(host_kms) != kms::portable_url(recorded_kms) {
                    return Err(format!(
                        "home bucket {} pins KMS {recorded_kms:?}, but host configured {host_kms:?}",
                        entry.number
                    ));
                }
                let kms = named(vars, host_kms, Origin::Host, KMS_VAR, None)?;
                Ok(HostKms::Named(host_kms.to_owned(), kms))
            } else if vars.get(MASTER_KEY_VAR).is_some() || vars.get(MASTER_KEY_FILE_VAR).is_some()
            {
                Err(format!(
                    "home bucket {} pins external KMS {recorded_kms:?}, but host configured \
                     bucket KMS (master key)",
                    entry.number
                ))
            } else {
                let trust = Trust::of(vars)?;
                let kms = named(
                    vars,
                    recorded_kms,
                    Origin::Recorded(&trust),
                    "the home bucket's registry",
                    None,
                )?;
                Ok(HostKms::Named(recorded_kms.to_owned(), kms))
            }
        }
        (None, Some(recorded_master)) => {
            if let Some(host_kms) = vars.get(KMS_VAR) {
                return Err(format!(
                    "home bucket {} pins bucket KMS master key {recorded_master:?}, but host \
                     configured external KMS {host_kms:?}",
                    entry.number
                ));
            }
            let keys = MasterKeys::from_vars(vars)?.ok_or_else(|| {
                format!(
                    "home bucket {} pins master key {recorded_master}, but neither \
                     {MASTER_KEY_VAR} nor {MASTER_KEY_FILE_VAR} is set",
                    entry.number
                )
            })?;
            if !keys.ids().iter().any(|held| held.to_string() == recorded_master) {
                return Err(format!(
                    "home bucket {} pins master key {recorded_master}, which this host has not \
                     (it has {})",
                    entry.number,
                    keys.named_ids()
                ));
            }
            let bucket = bucket().map_err(|why| {
                format!(
                    "{MASTER_KEY_VAR}: the bucket KMS keeps tenants' KEKs in the host's bucket: \
                     {why}"
                )
            })?;
            Ok(HostKms::Bucket(Arc::new(BucketKms::new(bucket, keys))))
        }
        (None, None) => from_vars(vars, bucket),
    }
}

/// cladefs: the same, of `vars`, the host's environment as it read it once ([`Vars::from_env`],
/// board 8593), which its [`HostKmses`] keeps.
pub fn from_vars<B: Bucket>(
    vars: &Vars,
    bucket: impl FnOnce() -> Result<Arc<B>, String>,
) -> Result<HostKms<B>, String> {
    match vars.get(KMS_VAR) {
        Some(url) => {
            let kms = named(vars, url, Origin::Host, KMS_VAR, None)?;
            Ok(HostKms::Named(url.to_owned(), kms))
        }
        None => over_bucket(vars, bucket),
    }
}

/// The KMS named by `url`, with the credentials `vars` give, sharing `keys=FILE` cells in `files`.
fn named(
    vars: &Vars,
    url: &str,
    origin: Origin,
    source: &str,
    files: Option<&kms::OverrideFiles>,
) -> Result<kms::Shared, String> {
    let given =
        [MASTER_KEY_VAR, MASTER_KEY_FILE_VAR].into_iter().find(|name| vars.get(name).is_some());
    if let Some(name) = given {
        log::warn!("cladefs: {name} is set, and unused: {source} names the KMS");
    }
    kms::from_url_with_files(url, vars, origin, files).map_err(|why| format!("{source}: {why}"))
}

/// cladefs: the bucket KMS over `bucket()`, given master keys, as [`from_vars`] chooses it when no
/// KMS is named; else refused ([`no_kms`]).
fn over_bucket<B: Bucket>(
    vars: &Vars,
    bucket: impl FnOnce() -> Result<Arc<B>, String>,
) -> Result<HostKms<B>, String> {
    let keys = MasterKeys::from_vars(vars)?.ok_or_else(no_kms)?;
    let bucket = bucket().map_err(|why| {
        format!("{MASTER_KEY_VAR}: the bucket KMS keeps tenants' KEKs in the host's bucket: {why}")
    })?;
    Ok(HostKms::Bucket(Arc::new(BucketKms::new(bucket, keys))))
}

/// cladefs: the host's single-bucket KMS wrapper, supporting live reload (`keys=FILE` overrides
/// and `CLADEFS_MASTER_KEY_FILE`) and keyless tenant shredding against the host's bucket.
pub struct HostKmses {
    home: Arc<ObjectBucket>,
    own: HostKms<ObjectBucket>,
    own_key: KmsKey,
    /// The host's environment, as it read it once: zeroed when dropped (board 8593).
    vars: Arc<Vars>,
    /// The home bucket's number, cached once it has an identity (board 6400).
    own_number: Mutex<Option<u16>>,
    /// How long [`HostKmses::shred`] waits for events publishing.
    shred_within: Duration,
    /// Held by a reload ([`HostKmses::reload`]): one at a time.
    reloading: tokio::sync::Mutex<()>,
}

impl HostKmses {
    pub fn new(
        home: Arc<ObjectBucket>,
        own: HostKms<ObjectBucket>,
        vars: Arc<Vars>,
        home_number: Option<u16>,
    ) -> Self {
        let own_key = match &own {
            HostKms::Named(url, _) => KmsKey(url.as_str().into()),
            HostKms::Bucket(_) => KmsKey("the host's bucket KMS".into()),
        };
        Self {
            home,
            own,
            own_key,
            vars,
            own_number: Mutex::new(home_number),
            shred_within: SHRED_WITHIN,
            reloading: tokio::sync::Mutex::new(()),
        }
    }

    /// Shreds `tenant` in the host's bucket (doc-16, Shredding): replaces `tenants/<tenant>/kek`
    /// with a tombstone under a bucket KMS and publishes `TenantShredded` to `events`.
    pub async fn shred(&self, tenant: u64) -> Shredded {
        let own_override = match &self.own {
            HostKms::Bucket(_) => Some(None),
            HostKms::Named(url, _) => Some(Some(url.as_str())),
        };
        let shredded =
            shred_bucket_inner(&self.home, own_override, &self.vars, tenant, self.shred_within)
                .await;
        if let HostKms::Bucket(kms) = &self.own {
            kms.forget(tenant);
        }
        shredded
    }

    /// The home bucket's number, cached once it has an identity (board 6400): `None` is never
    /// cached, because an unformatted bucket acquires an identity on first cell creation.
    async fn own_number(&self) -> Result<Option<u16>, String> {
        if let Some(own) = *self.own_number.lock().unwrap() {
            return Ok(Some(own));
        }
        let own = identity::get(&*self.home).await.map_err(|err| err.to_string())?;
        let own = own.map(|identity| identity.number);
        if let Some(number) = own {
            *self.own_number.lock().unwrap() = Some(number);
        }
        Ok(own)
    }

    /// cladefs: reloads the host's KMS configuration that reloads live (board 8487; doc-16, What
    /// reloads): the `keys` file of a named KMS, or the master keys of a bucket KMS
    /// (`CLADEFS_MASTER_KEY_FILE`), read again and applied whole or not at all.
    pub async fn reload(&self) -> Result<Reloaded, Unreloaded> {
        let _one = self.reloading.lock().await;
        let mut reloaded = Reloaded::default();
        match &self.own {
            HostKms::Named(_, kms) => {
                let Some(names) = kms.names_dyn() else {
                    return Ok(reloaded);
                };
                let mut override_texts = HashMap::new();
                let Some(staged) = names
                    .reread_in(&mut override_texts)
                    .map_err(|why| Unreloaded::Malformed(format!("{}: {why}", self.own_key)))?
                else {
                    return Ok(reloaded);
                };
                self.cell_less(staged.renamed(), SEEN).await?;
                reloaded.renamed = staged.renamed().to_vec();
                kms::Staged::apply_all([staged]).expect("reloads are one at a time");
                reloaded.renamed.sort_unstable();
                reloaded.renamed.dedup();
                if !reloaded.renamed.is_empty() {
                    log::warn!(
                        "cladefs: the KMS's key overrides reloaded, renaming tenants {:?}",
                        reloaded.renamed
                    );
                }
            }
            HostKms::Bucket(kms) => {
                let identity_label = "the host's bucket's identity".to_owned();
                let number = within(identity_label.clone(), self.own_number())
                    .await?
                    .map_err(|why| Unreloaded::Unreached(format!("{identity_label}: {why}")))?
                    .unwrap_or(NAMED);
                let source = format!("bucket {number}'s bucket KMS");
                let given =
                    match (self.vars.get(MASTER_KEY_VAR), self.vars.get(MASTER_KEY_FILE_VAR)) {
                        (None, None) => {
                            return Err(Unreloaded::Malformed(format!(
                                "{source}: no master key given any more"
                            )));
                        }
                        (Some(_), Some(_)) => {
                            return Err(Unreloaded::Malformed(format!(
                                "{source}: both {MASTER_KEY_VAR} and {MASTER_KEY_FILE_VAR} are \
                                 set: give the master keys one way"
                            )));
                        }
                        (Some(text), None) => Arc::new(
                            MasterKeys::parse(text, MASTER_KEY_VAR)
                                .map_err(|why| Unreloaded::Malformed(format!("{source}: {why}")))?,
                        ),
                        (None, Some(path)) => Arc::new(
                            MasterKeys::from_file(Path::new(path))
                                .map_err(|why| Unreloaded::Malformed(format!("{source}: {why}")))?,
                        ),
                    };
                let held = kms.keys();
                if given.ids() == held.ids() {
                    return Ok(reloaded);
                }
                let (given_ids, held_ids) = (given.ids(), held.ids());
                let added: Vec<_> =
                    given_ids.iter().filter(|id| !held_ids.contains(id)).copied().collect();
                let removed: Vec<_> =
                    held_ids.iter().filter(|id| !given_ids.contains(id)).copied().collect();
                let _fence = if !removed.is_empty() {
                    let shared = kms.shared_keys();
                    let label = format!("bucket {number}'s KEK objects being made");
                    let guard = within(label, shared.sealing.clone().write_owned()).await?;
                    self.unrecorded(number, &removed).await?;
                    kms.check_unsealed(number, &removed).await?;
                    Some(guard)
                } else {
                    None
                };
                kms.set_keys(given);
                log::warn!(
                    "cladefs: bucket {number}'s bucket KMS: master keys reloaded, now {}",
                    kms.keys().named_ids()
                );
                reloaded.master_keys.push(MasterKeysReloaded { bucket: number, added, removed });
            }
        }
        Ok(reloaded)
    }

    /// Refuses removing `removed`, master keys of the host's bucket KMS, while the bucket's
    /// registry records one as its master key.
    async fn unrecorded(&self, number: u16, removed: &[MasterKeyId]) -> Result<(), Unreloaded> {
        if number == NAMED {
            return Ok(());
        }
        let registry = within(format!("bucket {number}"), identity::registry_once(&*self.home))
            .await?
            .map_err(|err| {
                Unreloaded::Unreached(format!("bucket {number}: its entry in the registry: {err}"))
            })?;
        let recorded = registry
            .and_then(|reg| reg.bucket(number).cloned())
            .and_then(|entry| entry.details.master_key_id);
        match recorded.filter(|id| removed.iter().any(|key| key.to_string() == *id)) {
            None => Ok(()),
            Some(id) => Err(Unreloaded::InUse(format!(
                "bucket {number}: the registry of buckets records master key {id} as its tenants' \
                 KEKs': rotate them under another first (cladefs-gc --rotate-master-key), then \
                 remove it"
            ))),
        }
    }

    /// Refuses renaming the KEKs of `tenants` if one has cells in the host's bucket, but for those
    /// whose heads say that nothing is wrapped under its name ([`keyless`]), `most` of them at most.
    async fn cell_less(&self, tenants: &[u64], most: usize) -> Result<(), Unreloaded> {
        /// Passes at most: each but the last found a cell made since the one before.
        const PASSES: usize = 16;
        // All of them again until nothing is new, so that a cell made while the heads were read,
        // another tenant's among them, which takes far longer than the listings, is found.
        let mut seen = HashSet::new();
        for _ in 0..PASSES {
            let before = seen.len();
            for &tenant in tenants {
                self.look_over(tenant, &mut seen, most).await?;
            }
            if seen.len() == before {
                return Ok(());
            }
        }
        Err(Unreloaded::Unreached(format!(
            "the host's bucket: cells of tenants {tenants:?} are made as fast as they are listed"
        )))
    }

    /// Reads the heads of `tenant`'s cells in the host's bucket that aren't in `seen`, and adds them
    /// to it, which holds `most` at most: refused at the first that isn't [`keyless`].
    async fn look_over(
        &self,
        tenant: u64,
        seen: &mut HashSet<CellId>,
        most: usize,
    ) -> Result<(), Unreloaded> {
        /// Heads read at once: a caller that kept asking for a cell left one each time, for good.
        const AT_ONCE: usize = 16;
        let bucket_name = "the host's bucket".to_owned();
        let unreached = |why: String| Unreloaded::Unreached(format!("{bucket_name}: {why}"));
        let before = seen.len();
        let read = |cell: Result<CellId, bucket::Refused>| {
            let new = cell.as_ref().is_ok_and(|cell| !seen.contains(cell));
            if new && seen.len() >= most {
                let why = format!(
                    "more than {most} cells to look at: a restart reads the overrides without \
                     looking, which is safe only if the tenants renamed have no cells left"
                );
                return futures::future::Either::Left(std::future::ready(Err(why)));
            }
            seen.extend(cell.as_ref().ok().copied());
            futures::future::Either::Right(async move {
                let cell = cell.map_err(|refused| refused.to_string())?;
                if !new {
                    return Ok((cell, true));
                }
                let head = head::get_record(&*self.home, cell).await;
                let head = head.map_err(|err| format!("the head of cell {cell}: {err}"))?;
                Ok((cell, head.is_some_and(|head| keyless(&head))))
            })
        };
        let cells = crate::cell::of_tenant(&*self.home, tenant);
        let mut cells = Box::pin(cells.map(read).buffered(AT_ONCE));
        // Each answer within the limit, not all: however many there are, a reload gets to the end.
        while let Some(read) = within(bucket_name.clone(), cells.next()).await? {
            let (cell, passed) = read.map_err(unreached)?;
            if !passed {
                return Err(Unreloaded::InUse(format!(
                    "{}: tenant {tenant}'s KEK would be renamed, and it has cells in \
                     {bucket_name} ({cell} among them), whose KEKs are wrapped under its \
                     name now and would open no more (board 2062): keep its name",
                    self.own_key
                )));
            }
        }
        drop(cells);
        if seen.len() > before {
            fail::fail_point!("bucket_kms::heads_read");
        }
        Ok(())
    }

    /// The host's own KMS, and its name.
    fn own(&self) -> (KmsKey, kms::Shared) {
        match &self.own {
            HostKms::Named(_, kms) => (self.own_key.clone(), kms.clone()),
            HostKms::Bucket(kms) => (self.own_key.clone(), kms.clone()),
        }
    }
}

/// cladefs: whether `head` is of a cell that is gone and has no key, wrapped under its tenant's KEK
/// or under its own: what is left of one whose making failed (`lifecycle::delete_untold`) as its
/// tenant's KEK was not to be had, or of one shredded. A cell deleted with its keys isn't.
fn keyless(head: &layout::Head) -> bool {
    head.deleted() && head.keks.is_empty() && head.deks.is_empty() && head.inherited.is_empty()
}

/// cladefs: how long [`HostKmses::shred`] waits for events publishing before reporting failure.
pub const SHRED_WITHIN: std::time::Duration = std::time::Duration::from_secs(30);

/// cladefs: the most cells [`HostKmses::reload`] looks at to rename tenants' KEKs: it keeps their IDs,
/// about 9 MiB.
const SEEN: usize = 1 << 18;

/// cladefs: how long [`HostKmses::reload`] waits for the bucket before refusing.
pub const RELOAD_WITHIN: Duration = Duration::from_secs(30);

/// cladefs: what `future` gives, within [`RELOAD_WITHIN`]; or, `what` not answered by then,
/// [`Unreloaded::Unreached`] (hotbed review 79).
async fn within<T>(what: String, future: impl Future<Output = T>) -> Result<T, Unreloaded> {
    tokio::time::timeout(RELOAD_WITHIN, future)
        .await
        .map_err(|_| Unreloaded::Unreached(format!("{what}: no answer within {RELOAD_WITHIN:?}")))
}

/// cladefs: what [`HostKmses::reload`] changed (board 8487).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reloaded {
    /// The tenants whose KEK's name changed, in order: an override added, changed or removed.
    pub renamed: Vec<u64>,
    /// The bucket KMSes whose master keys changed.
    pub master_keys: Vec<MasterKeysReloaded>,
}

/// cladefs: a bucket KMS's master keys reloaded ([`HostKmses::reload`]).
#[derive(Debug, PartialEq, Eq)]
pub struct MasterKeysReloaded {
    /// Its bucket's number: [`NAMED`] for the host's own, numbered none yet.
    pub bucket: u16,
    /// The keys added, the newest first.
    pub added: Vec<MasterKeyId>,
    /// The keys removed.
    pub removed: Vec<MasterKeyId>,
}

/// cladefs: why [`HostKmses::reload`] refused, changing nothing.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unreloaded {
    /// A file not to be read, or holding what is not one: naming it, and its line.
    #[error("{0}")]
    Malformed(String),
    /// What it would change is in use: a tenant's KEK renamed while it has cells, a master key
    /// removed while it is held.
    #[error("{0}")]
    InUse(String),
    /// A bucket to check is out of reach.
    #[error("{0}")]
    Unreached(String),
    /// The host has no reloadable KMS: no bucket of its own to check against.
    #[error("{0}")]
    Unsupported(String),
}

/// cladefs: the first tenant whose KEK object in `bucket`, `name`d so, is under one of `keys`, and
/// that key, if any: a listing of every tenant's, as [`rotate`] lists them, each request answered
/// within [`RELOAD_WITHIN`], however many tenants (hotbed review 78).
async fn sealed_under<B: Bucket>(
    bucket: &B,
    keys: &[MasterKeyId],
    name: &str,
) -> Result<Option<(u64, MasterKeyId)>, Unreloaded> {
    let refused = |refused: bucket::Refused| Unreloaded::Unreached(format!("{name}: {refused}"));
    let mut tenants = std::pin::pin!(bucket::prefixes(bucket, layout::TENANTS.to_owned()));
    while let Some(prefix) = within(name.to_owned(), tenants.next()).await? {
        let Some(tenant) = layout::tenant_of_prefix(&prefix.map_err(refused)?) else { continue };
        let got = within(name.to_owned(), bucket::get(bucket, &layout::kek(tenant))).await?;
        let Some(object) = got.map_err(refused)? else { continue };
        // An object that is no KEK object is opened by no key, removed or kept: none to keep.
        if let Ok(KekObject::Kek { master, .. }) = KekObject::decode(tenant, &object.bytes)
            && keys.contains(&master)
        {
            return Ok(Some((tenant, master)));
        }
    }
    Ok(None)
}

/// What [`HostKmses::shred`] did, bucket by bucket, each by its number (0: the host's own bucket,
/// numbered none).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Shredded {
    /// The buckets under a bucket KMS, and what destroying the tenant's KEK object there did.
    pub destroyed: Vec<(u16, Destroyed)>,
    /// The buckets under a KMS named by its URL, which keeps the tenant's KEK: to destroy there.
    pub named: Vec<(u16, String)>,
    /// The buckets it could not shred in, and why: shredding again finishes them.
    pub failed: Vec<(u16, String)>,
}

impl Shredded {
    /// Notes what destroying the tenant's KEK object in bucket `number` did: destroyed, or
    /// refused by the bucket (board 5861), shredding again to finish it.
    pub fn destroying(&mut self, number: u16, destroyed: Result<Destroyed, bucket::Refused>) {
        match destroyed {
            Ok(destroyed) => self.destroyed.push((number, destroyed)),
            Err(refused) => self.failed.push((number, refused.to_string())),
        }
    }
}

impl Kmses for HostKmses {
    fn of(&self, _bucket: u16) -> BoxFuture<'_, Result<(KmsKey, kms::Shared), Unfound>> {
        let own = self.own();
        Box::pin(std::future::ready(Ok(own)))
    }
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::bucket::PutMode;
    use crate::object_bucket::ObjectBucket;
    use ::formats::gates::OLDEST_WRITABLE_STORAGE;
    use object_store::memory::InMemory;

    /// `bucket`'s metadata written at `storage`, as a build of that level left it.
    async fn gated_at(bucket: &ObjectBucket, storage: u32) {
        let metadata = crate::metadata::Metadata::at(storage).encode().unwrap();
        bucket
            .put(layout::METADATA, bytes::Bytes::from(metadata), PutMode::Overwrite)
            .await
            .unwrap();
    }

    /// A `BucketKms` kept over a bucket below the write floor makes a tenant's first KEK once the
    /// bucket is ratcheted, with no restart (review 1457 #6289): the bucket's metadata is read again
    /// before the refusal, which went by the version cached when the bucket was opened.
    #[test]
    fn a_kept_bucket_kms_makes_a_kek_once_its_bucket_is_ratcheted() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let bucket = Arc::new(ObjectBucket::new(Arc::new(InMemory::new()), ""));
            gated_at(&bucket, OLDEST_WRITABLE_STORAGE - 1).await;
            bucket.ratchet().raise(OLDEST_WRITABLE_STORAGE - 1).unwrap();
            assert_eq!(bucket.ratchet().storage(), OLDEST_WRITABLE_STORAGE - 1);

            let keys = MasterKeys::parse(&"11".repeat(32), MASTER_KEY_VAR).unwrap();
            let kms = BucketKms::new(bucket.clone(), keys);
            let dek = Secret::from_bytes(&[0x42u8; 32]);
            let kek_key = layout::kek(7);
            let refused = kms.wrap(7, &dek).await.unwrap_err();
            assert!(
                matches!(
                    &refused,
                    Error::Io { source, .. } if source.kind() == std::io::ErrorKind::Unsupported
                ),
                "below the floor, no KEK is made: {refused:?}"
            );
            assert!(matches!(bucket.get(&kek_key).await, Err(crate::bucket::Error::NotFound)));

            // Another process ratchets the bucket; this one's handle still holds the old level.
            gated_at(&bucket, OLDEST_WRITABLE_STORAGE).await;
            assert_eq!(bucket.ratchet().storage(), OLDEST_WRITABLE_STORAGE - 1);

            kms.wrap(7, &dek).await.expect("the KEK is made once the bucket is at the floor");
            assert!(bucket.get(&kek_key).await.is_ok());
            assert_eq!(bucket.ratchet().storage(), OLDEST_WRITABLE_STORAGE);
        });
    }

    /// The tenant whose KEK the tests below rename.
    const TENANT: u64 = 7;

    /// Another, which the overrides name the same KEK for.
    const OTHER: u64 = 8;

    fn cell(id: u64) -> CellId {
        CellId { tenant: TENANT, id }
    }

    /// Makes `made` once the reload reads the heads of cells new to it for the `nth` time.
    fn make_at(bucket: &Arc<ObjectBucket>, made: CellId, nth: usize) {
        let (bucket, left) = (bucket.clone(), Mutex::new(nth));
        fail::cfg_callback("bucket_kms::heads_read", move || {
            let mut left = left.lock().unwrap();
            let now = *left == 1;
            *left = left.saturating_sub(1);
            if now {
                // Memory's bucket never waits.
                let made = crate::lifecycle::create(&*bucket, made, 5);
                assert!(futures::executor::block_on(made).unwrap());
            }
        })
        .unwrap();
    }

    /// A host's bucket in a store, and its KMS with an overrides file naming [`TENANT`]'s KEK.
    struct Renaming {
        home: Arc<ObjectBucket>,
        kmses: HostKmses,
        /// Has the file name the tenant's KEK, for the next reload.
        name: Box<dyn Fn(&str)>,
        _dir: Arc<tempfile::TempDir>,
    }

    impl Renaming {
        fn new(store: Arc<dyn object_store::ObjectStore>) -> Self {
            use extent_keys::kms::openbao::TOKEN_ENV;
            let dir = Arc::new(tempfile::tempdir().unwrap());
            let keys = dir.path().join("keys");
            // No server: a reload asks none.
            let url =
                format!("openbao://127.0.0.1:1/transit?key=t-{{tenant}}&keys={}", keys.display());
            let kept = dir.clone();
            let name = Box::new(move |key: &str| {
                let keys = kept.path().join("keys");
                std::fs::write(
                    keys,
                    [TENANT, OTHER].map(|of| format!("{} {key}\n", base32_id::Short(of))).concat(),
                )
                .unwrap();
            });
            name("first");
            let vars = Arc::new(Vars::new([(TOKEN_ENV.to_owned(), "token".to_owned())]));
            let kms = kms::from_url_with(&url, &vars, Origin::Host).unwrap();
            let home = Arc::new(ObjectBucket::new(store, ""));
            let kmses = HostKmses::new(home.clone(), HostKms::Named(url, kms), vars, None);
            Self { home, kmses, name, _dir: dir }
        }
    }

    /// Leaves in `bucket` what a making of `cell` that failed before it had a key does.
    async fn failed_making(bucket: &ObjectBucket, cell: CellId) {
        use crate::lifecycle::{self, Maker, OnHost};
        let maker = Maker { on: OnHost { incarnation: 101, copy: 1 }, token: 20, takings: &[] };
        assert!(lifecycle::delete_untold(bucket, cell, 5, maker).await.unwrap());
    }

    /// A making that failed as its tenant's key was not to be had leaves an ended head, which must
    /// not keep the tenant from being given the right key: every making that failed would (board
    /// 19989's heads, board 8487's reload). A cell with keys does, deleted or not, as does a live
    /// one yet to be given any.
    #[tokio::test]
    async fn a_making_that_failed_keeps_no_tenant_from_another_key() {
        use crate::key_records::Kek;
        use crate::lifecycle;
        let Renaming { home, kmses, name, .. } = Renaming::new(Arc::new(InMemory::new()));
        // More than are read at once.
        for id in 1..=40 {
            failed_making(&home, cell(id)).await;
        }
        name("second");
        assert_eq!(kmses.reload().await.unwrap().renamed, [TENANT, OTHER]);

        name("third");
        let refused = async |why: &str| {
            let refused = kmses.reload().await.unwrap_err();
            let named = format!("{} among them", cell(50));
            assert!(
                matches!(&refused, Unreloaded::InUse(said) if said.contains(&named)),
                "{why}: {refused:?}"
            );
        };
        assert!(lifecycle::create(&*home, cell(50), 5).await.unwrap());
        refused("a live cell yet to be given keys").await;
        // Its keys as a taking gives them.
        let mut head = head::get_record(&*home, cell(50)).await.unwrap().unwrap();
        head.keks = vec![Kek { generation: 1, wrapped: Wrapped(vec![1, 2, 3, 4]) }];
        let record = layout::Record::of(&head).encode().unwrap();
        home.put(&layout::head(cell(50)), record.into(), PutMode::Overwrite).await.unwrap();
        refused("a live cell").await;
        lifecycle::delete(&*home, cell(50), 5, 1).await.unwrap();
        refused("a deleted cell with its keys").await;
    }

    /// A cell made while the heads of failed makings are read, after the listing that names them,
    /// keeps its tenant's key as one made before does: whether its own tenant's heads are read or
    /// those of another renamed by the same reload, after its own.
    #[tokio::test]
    async fn a_cell_made_as_heads_are_read_keeps_its_tenants_key() {
        for nth in [1, 2] {
            let Renaming { home, kmses, name, .. } = Renaming::new(Arc::new(InMemory::new()));
            failed_making(&home, cell(1)).await;
            failed_making(&home, CellId { tenant: OTHER, id: 1 }).await;
            name("second");
            make_at(&home, cell(2), nth);
            let refused = kmses.reload().await.unwrap_err();
            fail::remove("bucket_kms::heads_read");
            let named = format!("{} among them", cell(2));
            assert!(
                matches!(&refused, Unreloaded::InUse(said) if said.contains(&named)),
                "made at {nth}: {refused:?}"
            );
        }
    }

    /// As many cells as a reload looks at pass, its second pass over them among them; one more is
    /// refused.
    #[tokio::test]
    async fn a_reload_looks_at_so_many_cells_and_no_more() {
        let Renaming { home, kmses, .. } = Renaming::new(Arc::new(InMemory::new()));
        for id in 1..=3 {
            failed_making(&home, cell(id)).await;
        }
        kmses.cell_less(&[TENANT, OTHER], 3).await.unwrap();
        let refused = kmses.cell_less(&[TENANT, OTHER], 2).await.unwrap_err();
        assert!(matches!(&refused, Unreloaded::Unreached(_)), "{refused:?}");
    }

    /// Failed makings that take longer to read than a reload waits for an answer, each answered in
    /// time, don't fail it: nothing ever removes them.
    #[tokio::test(start_paused = true)]
    async fn a_reload_gets_through_any_number_of_failed_makings() {
        use object_store::throttle::{ThrottleConfig, ThrottledStore};
        let store = Arc::new(InMemory::new());
        let bucket = ObjectBucket::new(store.clone(), "");
        for id in 1..=100 {
            failed_making(&bucket, cell(id)).await;
        }
        let wait_get_per_call = RELOAD_WITHIN / 5;
        let slow = ThrottleConfig { wait_get_per_call, ..ThrottleConfig::default() };
        let Renaming { kmses, name, .. } =
            Renaming::new(Arc::new(ThrottledStore::new(store, slow)));
        name("second");
        let began = tokio::time::Instant::now();
        assert_eq!(kmses.reload().await.unwrap().renamed, [TENANT, OTHER]);
        assert!(began.elapsed() > RELOAD_WITHIN, "{:?}: no wait to outlast", began.elapsed());
    }
}
