# Reading a named version after its name goes away

Board 17046 · main `8d907edf4b` · [retention decision](https://hotbed.semistrict.com/questions/725)

An NFS client mounts version 42. Its first read touches block A. On another host the
writer drops 42, overwrites B and compacts its current data. A collector pass runs.
The first read of B must return **42's B**, even if neither RAM, disk cache nor a peer
has ever seen B. A new open of 42 fails. An existing fork can outlive the export.
After both are gone a later pass can delete the old objects, subject to other roots
and whole-segment granularity.

The name controls admission. A reference keeps the entire origin recoverable.
An open reader owns that protection through its last use. Make these three facts
independent of where the part cache places bytes.

## What main does

| Path | What the code actually relies on |
| --- | --- |
| Make, drop, share | `OpenCell::make_version` commits a cut locally and records the source path under `versions_ops`. `Uploader::versions` distinguishes local cuts from names acknowledged in the head. A local drop waits through the cut's upload so replay cannot restore it. `share_version` waits for upload. |
| Resolve | `cladefsd::cells::opened_version` checks cross-tenant access first. A same-tenant cold miss syncs matching writers, treats a fenced writer's bucket history as authoritative, waits for a closing maker via `version_made_of_on` and `closed_on`, then reads trusted. The kept and already-made directory shortcuts can bypass that read. `held_at_version` also uploads the open source before checking a restore of itself. |
| Keep | `Cache::versions()` rotates across healthy shards. The daemon holds by path, creates a version directory, inherits public markers, lingers and retries failed removals. Two paths can recover one origin twice. `local_cell::upload::Shared::version` already recovers an immutable layer through `recover_version_with_head`. Its private `AtVersion` remembers origin, ID, state, sealing ring and exact-checkpoint evidence. |
| Mount and warm | `mounted::VersionImage` opens the read-only block device over `PinnedVersion`. `Kept::pins` prevents local close. `named_in_head` checks the ID via `head::get`. Neither publishes a reference (board 17066). `warm_version` can schedule hydration then release the held cell. A warm hit alone proves nothing about the name. |
| Serve | `export::start_now` forces an immutable export onto a temporary ephemeral child, registers it, and supplies that ID to the in-process disk or a scoped VM socket. Stop tears it down and retries failed child deletion. `host_cell::fork_ephemeral_on` journals the child. `lifecycle::fork_ephemeral_with` writes the index and reference in the parent's bucket, checks decommission and the trusted name, and ensures a checkpoint. This is why B survives. |
| Fork | The named persistent path opens locally and `Shared::start_fork` runs `fork_claimed_with_token` behind it. The child's making, reference, trusted check, checkpoint and completion precede child uploads. A failed making fails the child's uploading. A live fork separately holds a scratch version against explicit drop and pruning. |

## Proposed ownership and read interface

One table on `cladefs_core::Host`, scoped to its bucket configuration. Resolve aliases
to the same root registry and authoritative member. Include the bucket namespace
(even for unrouted buckets), full `CellId` including tenant, and nonzero version ID.
The cut is `Origin { parent: cell, at: named.at, epoch: named.epoch }`. Compare **both**
coordinates. A taking, latest end, share bit, cache shard and requested child size
can all change independently of this identity. An unrelated registry can issue the
same IDs. Never key by path, a credential-bearing URL, or a bare segment number.

Proposed Rust boundaries, with errors and buffer lifetimes abbreviated here.

```rust
struct VersionName { bucket: BucketIdentity, cell: CellId, id: NonZeroU64 }
struct VersionData { name: VersionName, origin: Origin, kind: Kind, state: Arc<State> }
struct VersionReader { data: Arc<VersionData>, hold: Arc<Protection>, access: Access }

impl Versions {
    async fn open(&self, name: VersionName, request: Consumer) -> Result<VersionReader>;
}
impl VersionReader {
    fn info(&self) -> Result<ExtentInfo>;
    fn root(&self) -> Result<&[u8]>;
    async fn read(&self, extent: ExtentId, offset: u64, dst: &mut [u8]) -> Result<()>;
    async fn place(&self, extent: ExtentId, pages: PageRange) -> Result<SlabGuard>;
    fn fork_source(&self, child: Child) -> Result<ForkSource>;
}
```

* Keep the fields private. Only a reader can construct a slab guard, disk adapter
  or fork source. Each owns a use of that reader. Bind a fork request to the
  authorized destination tenant and consume its grant once. A mount or prefetch
  grant cannot mint a fork. No public unguarded state, keys,
  raw slab pointers or constructor from a cached map. Share extent resolution and
  fetching with `cladefs_core::read_only`. Keep SQLite's latest-state selection
  and pin policy separate. The disk adapter implements read operations for
  `BlockDevice::open_read_only` and refuses mutations. Use the historical root,
  capacity and extent map. Check used bytes, offsets and rounding before allocating.
  Keep legacy capacity handling and logical image size distinct from child growth.
* Under the table lock, reserve or join an in-flight operation for the exact cut.
  Install the operation before I/O. A single daemon-owned task drives publication
  and recovery. It holds a use until all admitted waiters have taken theirs or gone.
  Await outside the lock. A cancelled leader cannot strand followers. A failed
  operation wakes them with its error and removes only its own slot. A refused
  consumer drops only its reservation. Never share a caller's authorization.
* Keep one authenticated layer (`Recovered::layer`) and its decoding evidence.
  A weak live entry lets new consumers find it even under eviction. The idle LRU
  may own data alone. Use `Decoded`'s map accounting and `CachedAuth` checks,
  extending them to cover replayed state and its authenticating keys. Charge shared
  maps once, also while active, and charge root, key material, slots, waiters and
  recovery scratch. Integrate with `governed_bytes_on` and `trim_derived_caches`.
  Bound outstanding opens and cleanup, evict idle data first and backpressure
  before allocations. Retain per-tenant and total in-flight budgets, the existing
  part cache and slab arenas. Never create a page cache for each reader.
* Keep the live reader's sealing ring, revocation registration and exact-checkpoint
  evidence out of idle data. Re-establish checkpoint evidence for a new lifetime.
  A decoded layer never proves a checkpoint still exists. Preserve the distinction
  between the parent's sealing keys and `Ring::for_version`. On inheritance use
  `inheriting_from_bucket` and install a refreshed ring only if its predecessor
  is still current. Never let a failed refresh expose a revoked key.

## Admission, including a cache hit

1. Resolve the caller, operation, target tenant, granted scope and expected kind.
   For a local owner's pending cut keep the sync/close ordering above, including
   cancellation and the fenced-writer case. Use the path registry only as a hint.
   Coalesce concurrent syncs. Never wait for close while holding the maker open.
   On a same-tenant miss follow the existing writer sync path even if the
   in-memory source hint was lost. Propagate errors other than the explicit
   fenced-writer case. A pending cut is never a negative cache entry.
   Cross-tenant requests use only uploaded names and never force a local upload.
   Preserve the local make reply and the separate live-fork scratch path.
2. Find a candidate origin from trusted state or cached metadata. For a miss,
   preflight access before publishing. No plaintext, prefetch, child key, device
   or endpoint is available to the caller yet. Reserve a use of the exact live
   reference or publish one as below. Never join a closing reference.
3. **After publication**, for each caller take a fresh `states::read_trusted`
   in the parent bucket. This is the name and share decision for this open.
   Reject a missing, ended, shredded, pending or wrong-kind cell, a missing name
   or a mismatch in ID, parent, at or epoch. A mid-take retries within bounds,
   then fails. Check the joined state even when the taking record's ETag matches.
   An unrelated advance of the writer's end is fine. Never reinterpret an old
   layer as the new cut. On disagreement discard the candidate and resolve afresh
   within the retry bound, or refuse.
4. For a fork or warm request require the current share bit when
   `layout::crosses(cell, request.tenant)` is true. Use the consumer's
   authorized destination tenant. The reference key carries the source
   tenant. Substituting that key's `child.tenant` into the share check in
   `fork_ephemeral_with` would silently authorize a foreign caller.
   Default-tenant bases can be forked without sharing, but require a live name too.
   Preserve owner `ENOENT`, cross-tenant `EACCES` without disclosing existence,
   shred `EACCES`, and actual storage errors. A shared version grants the existing
   fork rights only. It creates no new permission to export or mount.
5. Use the validated head to acquire keys and recover at the cut if necessary.
   Register the source halt and key hold, then perform the same ordered revoke
   and forget recheck as `ReadOnlyCell::open` before handing out the handle.
   Revalidate cached authentication against the current ring. Include these
   readers in event-gap reconciliation. A transient KMS refusal fails affected
   work, and a new authorized open can refresh. Check both source and destination
   revocation on behalf of a foreign caller. Forget or shred halts affected
   readers, invalidates derived caches and drains mappings. GC retention grants
   no exception. Preserve public-base inheritance and prediction scope. Choose
   the consumer's arena on each access, sharing only explicitly public pages.
   No shared handles, recording histories or private arena FDs across tenants.

Drop and unshare prevent subsequent admission. An operation overlapping the
change may succeed if its decisive trusted read preceded the change. An admitted
reader owes no periodic name check. Treat a new control request returning an
existing device or address as admission too, preserving idempotence while
authorized. Do not tear down the first user's device on refusal. Connections
within an already granted export use that export's lifetime and existing access
controls. A restarted worker opening by name needs a new admission. On a hit
the existing device must match the newly authorized cut before returning it.

## Who keeps B

| Mechanism | During a partition | After loss | Compatibility |
| --- | --- | --- | --- |
| Ublk's local hold | No collector protection | Vanishes with process | No bucket effect |
| SQLite reader pin | Refresh about every 200 s. Halt with `ESTALE` after 9 min without confirmation. GC can reap after 10 min by bucket clock. | Automatic expiry | Requires storage 8, layout 41. Protects latest uploaded end, or parent of an untouched fork. |
| Host-incarnation reference | No deadline. A cold fetch can stall or fail transiently, then retry on the same handle. | Retire after proven loss | Existing empty ephemeral keys, understood below 8. Already counted by writer and collector. |

Use the last mechanism for **all** named-version consumers, including warm work.
A ten-minute partition is indistinguishable from a dead host to a timer. Expiring
the reference would require halting an export and revoking every mapping before
expiry, including during a pause. A longer timer has the same problem. Keep
SQLite unchanged. Preserve all existing gates, including storage 3 for Disk,
root representation checks against the destination bucket and old flat paths.
Use the parent's own bucket for reference, index, tombstone and authoritative
reads even with a marked mirror. Never send a new key kind to an old collector.

### One reader incarnation per serving lifetime

Give the daemon's nonrecoverable readers their **own** ephemeral host directory
with the existing format-2 `incarnation` file. Reuse the codec and durable
`host_fs` operations. Factor directory ownership out of `ephemeral_host::open_on`
so this cannot replace the host of actual ephemeral cells. No new record fields,
magic paths in `Entry`, fake cell, directory per version or child head. A single
incarnation shared with ordinary ephemeral cells would make it unsafe to retire
all abandoned reader publications on restart. Those cells can survive a crash.

Use a stable, exclusively locked directory under the configured ephemeral journal
root, or a designated persistent daemon state directory for installations without
that journal. Resolve this at configuration time, independent of healthy shard
selection. Support existing managed-disk installs with a stable configured disk
root when no journal is configured. Never switch roots on I/O failure. Provision
it before enabling the path, including for mounts. Report absence of durable
state explicitly and keep the old path during rollout until this is covered.
No per-open local fsync. Before publishing anything, persist a new random odd
incarnation with the same uniqueness assumption as today's hosts. Scope it to
one bucket registry. Persist its association operationally in host inventory.
Do not silently repoint a journal at another registry.

Expose the reader incarnation alongside the existing one in stats, logs and
operator inventory. Reject self-decommission of either live identity. A remote
operator must **first** establish permanent loss of the host, including any
surviving workers, then decommission both identities in every relevant registry.
A missing heartbeat, event or bucket outage never suffices. If a tombstone is
observed while live, halt admissions and affected I/O and force teardown. This
limits damage from operator error. It cannot protect a wrongly retired, isolated
host. A tombstone takes precedence over an empty index.

On restart acquire exclusive ownership, prove the old workers and mappings can
no longer serve (including external processes), then use the existing
`lifecycle::decommission` for the previous **reader** incarnation only. It writes
tombstones first, re-reads registry membership, and drains indexed references
in batches. Repeat to completion before replacing the file. Crash between steps
repeats retirement idempotently. Never resume an old incarnation. If a member is
unreachable retain the old identity and fail new reader initialization until
recovery. Keep unrelated services independent. A lost directory requires the
same inventory-based retirement as lost ephemeral storage. Downgrade drains and
retires the reader identity first, or explicitly retires the lost process out of
band. Old binaries can collect these keys but do not manage the second identity.
Cost includes durable tombstones per retired reader incarnation per bucket.
Initialize lazily on first use, with prior-incarnation cleanup scheduled at boot.

### Publish and release

1. On first use reserve a fresh allocator object ID in the existing `child`
   position of `layout::ephemeral_index` and `ephemeral_reference`. Use the
   **source tenant**, so GC's shredded-child-tenant rule cannot cut off another
   valid reader on target-tenant shred. Never give this ID to a cell.
   A real fork always gets a different ID. The keys encode parent and
   `at`. They do not encode the version ID or epoch, hence the exact check.
2. Install a cleanup owner before the first write. Confirm the index first,
   then the reference. Check the incarnation tombstone after publication and
   perform the trusted check above. Refusal, cancellation or recovery failure
   drains all work under this ID before retiring it. No release on a cancelled
   caller while the operation still owns a use.
3. Serialize reservation and last release under the same host slot lock.
   A join either increments a live use before closing or takes a fresh ID.
   Count the reservation during the joiner's trusted read. If the original
   user leaves first, the reservation alone keeps the reference alive. On
   success transfer that use to the reader without a gap. On cancellation
   or refusal release it under the same lock. Only zero uses permit detaching.
   Detach the closing reference by identity. Never resurrect it. After drain delete
   its reference, then its index. Retry under daemon cleanup tracking with
   backoff, no bucket I/O under the lock. A failure may retain data longer.
   A late success must never remove a replacement slot.
4. A DELETE sent during close may land *after* a later open. The two keys
   differ even on the same host, tenant and cut, including their index keys.
   This is the constraint in [the mirror dead end](../../dead-ends/lease-fenced-mirror-deletes.md).
   A timeout bounds neither execution nor arrival.

In the uncontended case, retention costs one ID, two creates, one tombstone
check and two deletes per reference lifetime. Joins add no reference writes.
Every open still pays for its own trusted read and authorization. Count those
separately from recovery, ID allocation, key service calls, background index
scans and boot retirement when measuring cold and warm forks on board 17083.

There is a second race. A retried CREATE can succeed, be cleaned up and then
land again **after** both deletes. For this path use a single dispatch per key
(`ObjectBucket::put_once` with create semantics, routed to the right member,
including equivalent behavior in simulation). Audit backend retries. Do not
blindly reuse `bucket::create`'s retry loop. After ambiguous failure start a
new attempt with a new ID. An uncertain index alone cannot keep bytes alive
and no reference is sent until its index is confirmed. An uncertain reference
must stay discoverable. Until it is observed, retain its index. Observation
of the single PUT proves it cannot land again. Then delete in order. Never
use a missing GET to prove an in-flight PUT cannot arrive.

Bound memory with a paginated background reconciliation of this incarnation's
index (including idle periods). Register each ID before dispatch and keep it
registered through publication, reservations, reads and drain. A scan can
delete an entry only after **both** checks below.

1. After listing, check the ID under the slot lock. Skip any registered ID.
   Abandoned IDs never return, so release the lock before I/O.
2. Observe the exact reference in the parent bucket. If it is missing, leave
   the index in place and revisit it on a later pass. On error retain the
   index and retry with backoff. Only a positive observation allows the scan
   to delete the reference and then its index.

For example, a publisher can cancel with its PUT unanswered and give up its
registration. The next scan sees only the index and leaves it alone. When
the PUT lands, a later scan can still find and remove the reference. If it
never lands, the index-only entry may remain until retirement. This also
covers a lost reply to a successful reference delete. Meter these entries,
back off scans, cap pending work and expose cleanup debt.
A late index after retirement can be removed by another
index drain. It retains no origin. A reference landing after retirement is
covered by the permanent tombstone and `Collector::retired_ephemeral`, including
the unchanged-listing check. This is why boot retirement is independent of the
writable host's journal. Include index-only and unindexed cases in fault tests.

## Why collection is safe

Let P be the landing of the reader reference, V the trusted observation of 42,
D its removal, H a pass's trusted state read and L its subsequent origin listing.
For an admitted open racing a drop, **P precedes V precedes D**. A pass seeing
42 at H keeps the cut. A pass seeing the drop has D before H before L, so it
sees the reference if anything still depends on it. A pass already past L
before P could only have seen 42, or the open could not pass V. This uses the
existing bucket consistency and trusted-history rules, including unique committed
cuts and the existing prohibition on reviving dropped names. Skipped passes
delete no data.

Keep `survey`'s post-state delimiter listing of `refs/<at>/`, the stale-pin
relist in `active_referenced`, and skip invalidation for a newly seen origin.
A flat paginated scan can miss a reference replaced behind its cursor. For a
new fork require its own reference **before** its own final trusted check. If
D precedes that check the fork fails. Otherwise the child reference already
stands before a pass seeing D starts its relist, even with expired pins nearby.
Check mixed pins and page boundaries in simulation. Preserve `keep_origins`'s
whole state and recovery inputs and `Pass::dead`'s transitive retention of a
deleted cell's parent reference. A reader of a version of a fork protects that
cell's named cut, including inherited extents.

`local_cell::relocations` unions named cuts with `lifecycle::referenced_at`,
which already includes ephemeral keys. It normally avoids copying these
segments. That optimization is advisory. Even a missed hint can only move the
writer's current data. It cannot alter the historical locations. The collector
alone deletes the old objects. Releasing the last reference permits a future
pass to reclaim objects once no other version, child, pin, mirror, recovery
dependency or live extent needs them.

## Handing off and stopping

* **Warm and restore.** Prefetch, prediction, queued hydration and restore checks
  own uses through their actual completions. Idle metadata has none. Keep
  public markers and per-tenant read evidence independent of path removal.
  For `Connection::opening_held` restoring into an existing directory, preserve
  `held_at_version`'s exact comparison, zero-extended growth check and refusal
  of changed extents. A new destination uses the real fork path.
* **Persistent fork.** Pass an owned use with `LocalFork` into the making task,
  alongside any scratch hold. A local reply can still precede bucket completion.
  The provisional child borrows this use for every inherited read until
  `fork_claimed_with_token` establishes the independent clone reference and
  finishes the trusted check, checkpoint, inheritance and conditional head
  transition. Preserve mirror handoff and its hold in the parent bucket.
  On failure halt the provisional child, stop new reads, drain outstanding
  borrowers and give up only this making. Never drop the use merely because
  the task returned an error. Preserve placement, growth and upload barriers.
  After crash, adoption must establish or verify the child's own protection
  before serving. An unfinished making without a valid name or completed
  child fails closed. A local reply alone promised no bucket durability.
* **Ephemeral fork.** Retain the real child's durable journal, own incarnation
  reference, post-publication checks, checkpoint and local installation.
  Release the reader only after success or complete unwind. Reader retirement
  cannot affect this child's reference or migration.
* **Ublk, NFS and 9P.** Use the protected read-only block adapter for historical
  disks. Keep `VersionImage`'s checked ranges, holes and charged completion
  buffers. Replace the temporary child in the export spec with a typed reader
  or a scoped read-only socket bound to that reader. Never resolve the ID to
  today's writer. Keep version zero, writable dirty accounting, capture and
  commit barriers unchanged.
* **Drain.** Close admission and stop producers. Join workers, callbacks and
  asynchronous reads through completion or confirmed cancellation. Revoke
  external mappings, wait for unmap acknowledgement or proven process exit,
  then release slab guards and finally the protection. A failed detach or
  timeout keeps its owner until teardown completes. Apply the same ordering
  to partial startup, disconnect, forced stop, shred and SIGTERM. Do not tie
  release to the control connection, a slot eviction or the last fetch alone.

## Verification boundary

[VersionReaders](../../specs/version-readers/VersionReaders.tla) models two
overlapping reference lifetimes, an always-warm stale candidate, a foreign
join, a fork, a superseded block and a concurrent pass. A second consumer of
the first reference reserves, checks permission and leaves independently.
It can outlive the original consumer, even while awaiting authorization.
The reader host can be partitioned while writer and collector progress.
The last outstanding use stands for a
read or mapping. A crash ends all local uses only once external work has
stopped. The model assumes this quiescence. The implementation must establish
it even for external workers that survive a daemon crash. The model folds
index publication into dispatch and ordered successful deletes into one
step plus a delayed duplicate. A new boot uses disjoint
keys. An unanswered PUT that never lands has no effect on data retention.

`Authorized` checks admission, `Protected` and `LateSafe` check ownership,
`ColdBytes` checks availability of the original object, and `Tracked` checks
cleanup reachability. `Reclaim` requires eventual deletion after the writer moves
on and all users leave, assuming reconnection, eventual retirement of dead
hosts, resolved requests, fair cleanup and recurring passes. Safety makes no
such timing assumption. Run `bazel test //specs:version_readers_tla_test`.
Each row names the broken rule configurations and intact witnesses in
[`mutations/`](../../specs/version-readers/mutations). The runner requires
the specified invariant or temporal property to fail.

| Obligation | Mutation | Reachable with all rules |
| --- | --- | --- |
| Recheck the cut and the caller | NoPostCheck, NoExactOrigin, NoReauthorize | ReachesFailedReclaim, ReachesMismatch, ReachesRejectedHit |
| Retain the original object through a pass | NoRelist | ReachesColdRead |
| Serialize same-reference admission and last release | NoJoinClosing, NoHoldReservation | ReachesJoin, ReachesReservation |
| Close only after the final use | NoDrain, NoHandoff, NoCheckFork | ReachesDraining, ReachesHandoff, ReachesRefusedFork |
| Isolate retries and concurrent index scans | NoFreshKey, NoCheckOwner | ReachesReopen, ReachesConcurrentScan |
| Keep unresolved writes discoverable | NoTrackCreate, NoObservePut | ReachesCancelledPut, ReachesPendingScan |
| Distinguish a partition from permanent loss | NoRetireDead | ReachesOutage, ReachesRetirement |
| Reclaim even with delayed requests | NoReapLate | ReachesLatePut, ReachesLastRelease |

This finite model abstracts trusted reads, index routing, bulk recovery,
physical DAX teardown, keys and byte authenticity. It assumes the existing
bucket, mirror, ephemeral and reader-pin protocols. It cannot test the Rust
implementation, prove a partitioned process dead or predict fork cost.

## Implementation order

1. In parallel, extract [shared recovery](https://hotbed.semistrict.com/board/17078)
   and [reference ownership](https://hotbed.semistrict.com/board/17079).
   Check one recovery across shards and bounded memory independently of
   publication, restart, retirement and old-ratchet collection.
2. Combine them behind [per-consumer admission](https://hotbed.semistrict.com/board/17080).
   Exercise pending local uploads, refused joins, warm work and restore.
3. Migrate [ublk](https://hotbed.semistrict.com/board/17066),
   [forks](https://hotbed.semistrict.com/board/17081) and
   [read-only exports](https://hotbed.semistrict.com/board/17082) independently.
   Reproduce the mount gap before changing it. Check inherited reads during
   making and cold reads through both configured export backends.
4. [Combine workloads](https://hotbed.semistrict.com/board/17083) in MadSim.
   Demonstrate reclamation after faults and compare fork latency, bucket
   calls and memory per reader before retiring the old directory path.
