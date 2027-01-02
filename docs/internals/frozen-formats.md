# Frozen Formats and Storage-Version Ratchets

The user's rule (2026-11-23, updated 2026-12-24; doc-28): every persistent on-disk and bucket format family (bucket layout, bucket events, bucket metadata, WAL loss declarations, ephemeral hosts, extent frames, block devices, all KMS backends, Firecracker snapshot extent state, and machine snapshot metadata) is pinned by its golden corpus under `formats/<family>/`, while upgrade gating uses a single monotonic ratchet number stored in each bucket's metadata (`metadata.json`: `storage`, what its hosts write; `storage_versions`, every version the bucket may hold objects of).

## Baseline (2026-12-24)

cladefs was not in production yet, so every version before 2026-12-22's was dropped, once (hotbed question 742), and then storage version 13 for 14 (hotbed question 744): each family's `oldest` is its version of that day, and `OLDEST_STORAGE` is 14.
A bucket at 13 is converted, with its hosts stopped, by `cladefsctl sweep-storage` (`bucket_cell::upgrade`), the only code that reads it, which goes with the next storage version.
On 2027-01-02 the user agreed to drop cell directories and cell records, as no later daemon reads what one before it kept of its cells (question uq_8nK14NVdFFX2900S).
Everything below holds from there on; that a format is young, or that "nothing uses it yet", is no reason to drop another version.

## Versioning and upgrade rules

- **A field added is a new version of its family.**
  Moving every format to keep the fields it doesn't know was dropped (the user, 2026-12-23; `dead-ends/unknown-fields-kept-by-every-format.md`): don't start it again.
  Only the JSON of bucket metadata and WAL loss declarations keeps them (`#[serde(flatten)] unknown`), so a field is added there without a bump; keep that as it is.
  Bucket events are protobuf, but an older build drops what it doesn't know when it publishes, so a field there is a new version too.
- **Do not discourage new storage versions when they are the best design; ask the user for confirmation.**
  If bumping a storage version is the cleanest way to solve a problem, recommend it and ask the user directly in conversation for confirmation before making the change (never decide it on your own).
- **Old versions are ALWAYS readable.**
  Every later build must read every version from each family's frozen `oldest` through `current` (`oldest..=current` of its `formats::Format`, through `Format::check`) and refuse any other by name.
  Never make backwards-incompatible changes: stored data from every frozen version must remain readable indefinitely, with old types and decoders preserved and converted on read (e.g., `From<V46> for V47`).
  Nothing is rewritten in place to convert it.
- **New versions wait for the ratchet, and writing has a floor (the user, 2026-12-17; board 18791).**
  `format-bucket` starts a bucket at this build's `CURRENT_STORAGE`; `[bucket] ratchet = "manual"` (the default) leaves raising a bucket to `cladefsctl ratchet`, and `"latest"` raises the home bucket at each boot.
  A build reads `OLDEST_STORAGE..=CURRENT_STORAGE` and writes `CURRENT_STORAGE` and the one before it (`formats::gates::OLDEST_WRITABLE_STORAGE`), which keeps rolling upgrades and one-step rollbacks safe while mixed old and new hosts run side by side.
  It refuses, hard and by name, to write to a bucket below that floor (`GateError::BelowWriteFloor`, naming `cladefsctl ratchet`) or past its current (`GateError::AheadOfBuild`).
  Writers ask `formats::Ratchet` which version to write only where a format differs between the two; the per-format version numbers stay private to each format's decoder.
  When adding a new `storage` version `N+1`, keep the `N` encoder working, delete the `N-1` writer path in the same change, and fail hard (`ENOTSUP`) if a caller explicitly requests an `N+1`-only feature before the bucket is ratcheted.
  Upgrading across several storage versions goes through the last build that writes each, or ratchets first.
- **A bucket holding versions this build doesn't read opens with a warning (the user, 2026-12-22).**
  One still at such a version is refused (`GateError::Unread`).
  If one past it lists any in `storage_versions`, the daemon logs a warning and starts: new cells work, and an old cell is refused by name (`formats::Refused`) when something reads it.
- **The corpus is append-only.**
  An approved new version adds its cases (`CLADEFS_FORMATS_WRITE=1` on the family's corpus test writes the missing ones) and never edits, deletes or moves an old case, nor raises `oldest`.
  `scripts/format-freeze.py` refuses corpus edits, deletions, and raised `oldest` bounds in the commit-msg hook and in CI.
  The only way past it is a `Breaks-format:` line naming the question in which the user agreed to that break: `question uq_...`, a D7 question's ID, or `hotbed question N`, one from before.
- **Protocols between builds only grow.**
  The control, peer and machined APIs are held to the last build's by `buf breaking` (CI's `formats` job, `go/compat.sh`): a field is added, never changed or reused.
  Peers tell each other the range of versions they read and the one they write.
- **Enforce ratchets at compile time and test upgrade boundaries.**
  `Bucket::ratchet()` has no default implementation (wrappers must explicitly delegate or load the bucket's), and production encoders must take an explicit format/storage version rather than defaulting to `FORMAT.current` (default-to-current helpers stay `#[cfg(any(test, feature = "testing"))]`).
  Every format bump must test: (a) mixed-version / storage-`N` rollback readability across all writers, (b) in-flight crash recovery across an upgrade from `N` to `N+1`, and (c) `decode` rejecting illegal combinations of newly added fields.
  Any new protocol model rule/guard must ship with both a reachability witness (`check_reaches`) and a failing mutation (`check_mutation`).

Only what doc-28 explicitly leaves unfrozen (the VM process and daemon's intra-build wire, rebuildable caches, and diagnostics) stays unfrozen and exact (refused unless it is this build's).
