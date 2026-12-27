# Reading a named version after its name goes away

An NFS client opens version 42 and reads block A.
The owner drops 42, overwrites B and compacts the disk.
The collector runs.
When that client first asks for B, it gets **the bytes from 42**, even if B has never been on this host.
A new open fails.
After the last reader and dependent fork are gone, a later pass can reclaim B.

## What is shared

Each daemon has one [reader table](../../crates/cladefsd/src/versions.rs) for its bucket.
The key is the full cell ID (including tenant) and the version ID.
The trusted name gives the version's origin: a closed segment and its writer's epoch.
Cache shards only determine where bytes are cached.
A second shard cannot create a second recovery of the same live reader.

A slot holds a weak pointer.
Upgrading it reserves a use before any wait for authorization, skipping any reader whose pin has expired or whose ring was revoked.
If the last release won that race, the upgrade fails and the next open acquires a fresh expiring reader pin.
A per-slot lock serializes recovery.
Unrelated versions can open concurrently.
The table limits the number of slots to 4096 and queued callers per slot to 1024.

[VersionReader](../../crates/cladefs_core/src/read_only.rs) owns the immutable extent map, root, capacity, kind and keys, and a hold on its expiring [`ReaderPin`](../../crates/bucket_cell/src/reader_pin.rs) (`VersionHold`, over the `PinKeeper` that refreshes it).
A version's source can't be built without a hold, so no open reads one unprotected.
The governor counts recovered states held outside the decoded cache.
Warm work, mounts and forks all hold the same reader while they use it.
An idle checkpoint in the cache carries no right to read it.

## Opening a version

1. Check the trusted head.
   A local writer can have committed a version before uploading it.
   For a same-tenant miss, wait for the maker to upload it.
   A fenced writer defers to bucket history.
   A VM process's open names uploaded versions alone, and never makes a writer upload.
2. Check deletion, shredding, the origin and permission.
   Use the consumer's tenant to decide whether sharing is required.
   The pin lives under the source cell's `refs/<at>/reader-pins/<run>`, so shredding one consumer cannot release another consumer's protection.
   A cache hit still requires this check.
3. On a miss, acquire an expiring `ReaderPin` on `(origin.parent, origin.at)`.
   Reread the trusted name and check the origin, kind and permission again (releasing the pin on mismatch, expiry, error or cancellation).
   Start `PinKeeper` to refresh the pin.
   Only then recover and serve bytes.
   A drop or unshare before this check refuses the open.
   Afterwards, a drop or unshare blocks new consumers.
   Key revocation, shredding and the pin's expiry still halt affected reads.

The [read-only device](../../crates/cladefs_fs/src/storage/device.rs) serves immutable mounts directly, and 9P and NFS exports go through a VM socket scoped to the version's reader, which the export's helper process connects to.
There is no parent directory or writable export child.
Live disks keep their writable path.
The export holds its reader until the guest stops and the DAX mappings and pinned pages are released.
In-flight reads also own their source.

A real fork still creates a child.
It holds the reader until the child's head and its reference under the parent are written and the trusted name is read again (`lifecycle::fork_version_keyed_with`).
The reference keeps the origin from then on.
The last check matters even if the parent can still supply every byte: a version dropped, or no longer shared, must not gain a child.

## Why collection is safe

The collector reads the trusted state **before** listing `refs/`.
A pass that sees 42 keeps its origin.
A pass that sees its removal started that observation after the admitting check, which followed `ReaderPin::acquire`.
Its listing must therefore see the pin while a reader still depends on it.
Skipped passes delete nothing.
This relies on unique committed origins, a consistent listing and no revival of a dropped name.

The collector groups references by cell and segment.
Reader admission also checks the epoch.
The writer lists `refs/` too, when it relocates and when it [deletes its own dead data](writer-inline-cleanup.md).
Relocation deletes nothing: if it misses a pin, it writes blocks again for nothing and loses nothing.
Normal retention of checkpoints, segments and transitive parents applies.

## Expiration and cleanup

Each miss acquires a pin of its own (`<C>refs/<at>/reader-pins/<run>`, the run random), so a late refresh or delete can only touch the pin it was meant for.
A `PinKeeper` task refreshes it every `PIN_REFRESH` (~3m20s) within a local monotonic `PIN_LIVE` deadline (9 min — 1 min inside `PIN_STALE`, 10 min).
If the bucket is unreachable past `PIN_LIVE` or a refresh observes that the pin was reaped, `PinKeeper` marks the pin lost without sending further refreshes, so every `VersionReader`, `open_view()` handle, and `ExtentCache` page-in halts with `ESTALE` before the collector can reap the pin and its data.

When the last holder of the reader drops it, `PinKeeper` deletes the pin object with a bounded best-effort `DELETE` (`PIN_RELEASE_TIMEOUT`, 5 s).
On daemon crash or bucket outage during close, no per-disk reader journal, boot recovery scanner, or manual `DecommissionHost` is needed: the collector reaps the stale pin once `PIN_STALE` (10 min) elapses.

## Checking the contract

`bazel test //crates/cladefsd:cladefsd_test` covers cold reads, sharing and export teardown.
`bazel test --config=madsim //crates/cladefs:madsim_test` covers remote deletion, an interrupted cold read, pin expiry, collector races and inline cleanup.

The pin's protocol (acquire, verify, refresh, expire, reap) is model-checked by [`spec_models::reader_pins`](../../crates/spec_models/src/reader_pins.rs) (`bazel test //crates/spec_models:reader_pins_spec_test`).
