# Concrete bugs found during 2026-11-23 first-principles review

Strictly read-only findings against `main` at `c8faa2deb` (guest/Fxfs checks at `d6a346815`), independently verified by eight adversarial Codex `gpt-6.2-sol` (`reasoningEffort=high`) passes.
Items that did not pass verification (`block_device::decode_node` unreachable underflow, `sqlite_cladefs` negative-length casts/zeroing, and `Collector::unmade` unreachable `ObjectBucket` overflow) have been removed.

Serious bugs and code improvements below were filed to the team board on 2026-11-23 (`tag.review-2026-11-23=yes`); board IDs (and reasons where minor/already-filed items were skipped) are noted inline.

## Security, correctness & trust boundaries

1. **`BucketKms::held` can repopulate a shredded tenant KEK via TOCTOU race** *(filed: **`board 10555`**)*
   - **Location:** [`crates/bucket_cell/src/bucket_kms.rs:170-271`](../../crates/bucket_cell/src/bucket_kms.rs)
   - **Verified defect:** A cache miss reads `Instant::now()`, drops `self.held`, awaits the bucket GET, and unconditionally inserts the fetched KEK into `self.held` without a revocation generation check.
     If `destroy()` writes the tombstone and calls `forget()` while the GET is in flight, the stale KEK is reinserted and usable for up to 60 seconds from the read's start.

2. **Five fixed-width `bincode::deserialize` slice decoders silently accept trailing bytes** *(filed: **`board 10557`**; superseded by `board 10531`)*
   - **Location:** [`crates/bucket_cell/src/layout.rs:1153-1155`](../../crates/bucket_cell/src/layout.rs), [`crates/extent_frame/src/table.rs:193`](../../crates/extent_frame/src/table.rs), [`crates/extent_frame/src/segment.rs:82`](../../crates/extent_frame/src/segment.rs), [`crates/local_cell/src/layout.rs:495`](../../crates/local_cell/src/layout.rs), [`crates/local_cell/src/wal.rs:286`](../../crates/local_cell/src/wal.rs)
   - **Verified defect:** `bincode::deserialize` uses `allow_trailing_bytes()` (unlike `checkpoint.rs`'s varint decoder, which rejects them), violating `doc-28:110` ("Bincode reads of frozen types refuse trailing bytes").
     Note also that `bincode 1.3.3` internally overrides `with_limit()` with `Infinite` on slice deserialization.

3. **`MigrateFile` applies peer-supplied `holes` without file-range validation** *(filed: **`board 10559`**)*
   - **Location:** [`crates/cladefs/src/cladefsd/migration.rs:1280-1347`](../../crates/cladefs/src/cladefsd/migration.rs)
   - **Verified defect:** `MigrateFile` validates `offset`, `bytes.len()`, and `len`, writes data, and then iterates `holes` calling `file.punch(offset, len)` with zero validation that each hole lies within `0..len` (nor any count cap beyond the 16 MiB message limit).
     *(Note: staging opens with `data = false`, so it hits `DiskFile::punch` with checked `off_t`, not `pages.rs` unchecked addition.)*

4. **`copy_relocated` credits `segments.appended()` before `file.write_at()` succeeds** *(filed: **`board 10561`**)*
   - **Location:** [`crates/local_cell/src/cell.rs:2721-2736`](../../crates/local_cell/src/cell.rs), [`crates/local_cell/src/segments.rs:474,510`](../../crates/local_cell/src/segments.rs)
   - **Verified defect:** `copy_relocated` calls `state.segments.appended(open, at, len)` before `file.write_at(...)`.
     On write failure (`ENOSPC`/`EIO`), `let_go` does not undo `appended()`, leaving the failed range credited in look-ahead so a subsequent `see_ahead` can CRC, tag, or pack dead/zero bytes from the unsuccessful write.

5. **`UffdSecondStage::make_private` drops lock between budget precheck and mutation, allowing partial privatization on `ENOMEM`** *(filed: **`board 10563`**)*
   - **Location:** [`crates/cladefs/src/dax/uffd.rs:2135-2198`](../../crates/cladefs/src/dax/uffd.rs), [`crates/virtio_extent/src/protocol.rs:92`](../../crates/virtio_extent/src/protocol.rs)
   - **Verified defect:** The initial `private_max` precheck releases `self.pages` before reacquiring it to copy.
     A concurrent write fault can consume budget in between, causing the mutation loop to privatize the runs that fit before returning `ENOMEM`, violating `VIRTIO_EXTENT_T_PRIVATE`'s all-or-none contract.
     (A retry after partially privatizing named pages can also return `EINVAL` if an unnamed mapping disappeared.)

6. **`MemoryCell::window` premature `OnceLock::set` blocks retries, and `MemoryCell::reclaim` races `Mapper::map`** *(filed: **`board 10565`**)*
   - **Location:** [`crates/cladefs/src/memory_cell.rs:260-269,294-312,411-444`](../../crates/cladefs/src/memory_cell.rs)
   - **Verified defects:**
     - `self.window.set(shared.clone())` executes before fallible thread spawn and `create_memory_window_in_host_memory`; failure leaves `self.window` permanently set so retries fail with `EINVAL`.
     - `Mapper::map` names pages in the second stage before setting the `state.mapped` bit that `reclaim()` checks.
       A concurrent write fault can take the local `copy()` fast path, making a page private before `state.mapped` is set; `reclaim()` then skips that node and returns `Ok(())` with the private page still resident (confirmed reachable on Firecracker's restore path).

7. **Cross-bucket mirroring fails cleanup on Azure (`Deletes::Refused`)** *(filed: **`board 10567`**)*
   - **Location:** [`crates/bucket_cell/src/object_bucket.rs:1238-1242`](../../crates/bucket_cell/src/object_bucket.rs), [`crates/bucket_cell/src/mirror.rs:228,431-437`](../../crates/bucket_cell/src/mirror.rs)
   - **Verified defect:** Azure sets `Deletes::Refused`.
     An Azure destination publishes the mirror and then fails `pin.release` with `Unsupported`, leaking the destination pin; an Azure source fails give-up cleanup on matching holds before releasing the destination pin, leaking both.

8. **Inspection paths in `cladefsd::cells` can drop the final `Arc<OpenCell>` synchronously** *(filed: **`board 10569`**; sibling to `board 5635`)*
   - **Location:** [`crates/cladefs/src/cladefsd/cells.rs:858,1379-1388,1437-1455,1532-1546`](../../crates/cladefs/src/cladefsd/cells.rs)
   - **Verified defect:** `opened_version`, `list`, `stat` (already-open branch), `upload_statuses`, `follower_views`, and `FollowerStats::update` hold strong `Arc<OpenCell>` references without async `release().await`.
     If VM connection teardown releases its reference concurrently, `ListCells`/`StatCell`/`GetStats` can run `OpenCell::drop` synchronously on Tokio control workers, blocking in uploader shutdown and local close.

9. **`CellFile::parse` treats `ephemeral no` / `ephemeral false` as `true` and ignores unknown/duplicate keys** *(filed: **`board 10571`**; superseded by `board 10531`)*
   - **Location:** [`crates/local_cell/src/layout.rs:95-104,149`](../../crates/local_cell/src/layout.rs)
   - **Verified defect:** Checks `fields.contains_key("ephemeral")` ignoring the value, ignores unknown `key value` lines, and lets repeated keys overwrite earlier ones (`doc-28:109`).

10. **Ephemeral checkpoints overwrite view-deferred punches** *(already filed: **`board 5432`**)*
    - **Location:** [`crates/local_cell/src/cell/ephemeral.rs:481,637-672`](../../crates/local_cell/src/cell/ephemeral.rs)
    - **Verified defect:** A second checkpoint while a `View` still holds a freed run replaces `local-checkpoint`'s punch list with only the new delta; a crash before the view closes permanently leaks those allocated disk blocks until the whole segment is reaped.

11. **Guest `cladefs_vfs_get_acl` has a dead branch and can return `-ERANGE` on concurrent ACL growth** *(skipped: minor/unlikely)*
    - **Location:** [`guest/linux/fs/cladefs/super.c:440-475`](../../guest/linux/fs/cladefs/super.c)
    - **Verified defect:** Lines 471–472 are unreachable (lines 459–466 already handle `size <= 0`).
      On a writer, `get_inode_acl` can run without `inode_lock` while `setxattr` updates the ACL; if the ACL grows between the size probe and buffer read, the second `cladefs_getxattr` fails with `-ERANGE` without retrying.

12. **`cladefs_dax_grow_begin` calls `cladefs_fsync` before `cladefs_dax_drop`** *(filed: **`board 10573`**)*
    - **Location:** [`guest/linux/fs/cladefs/dax.c:4555-4569`](../../guest/linux/fs/cladefs/dax.c)
    - **Verified defect:** Calls `cladefs_fsync` (line 4563, which does not run C DAX writeback) *before* `cladefs_dax_drop` (line 4567, which writes back dirty ranges without guaranteeing a device seal).
      This violates the function's stated writeback-and-seal invariant and issues a premature sync (though writeback clips to old `i_size` and Fxfs zeroes the backing block itself, so user-visible data loss is unproven from this ordering alone).

13. **Consensus fencing in `cladefsd::peers` depends on substring-matching human error text** *(filed: **`board 10575`**)*
    - **Location:** [`crates/cladefs/src/cladefsd/peers.rs:1559-1572`](../../crates/cladefs/src/cladefsd/peers.rs)
    - **Verified defect:** `link_error` distinguishes `LinkError::Fenced` (which marks the entire writer replicator fenced) from `LinkError::Refused` via `status.message().contains("fenced")` on a `FailedPrecondition` status shared with format refusals containing peer-supplied text.

14. **`CellLogSource::read` silently returns a truncated short prefix on missing own-extent `NotFound`** *(folded into **`board 10537`**)*
    - **Location:** [`crates/local_cell/src/cell.rs:325-330`](../../crates/local_cell/src/cell.rs)
    - **Verified defect:** A missing own-extent file returns `Ok(out)` with whatever prefix was already built instead of surfacing an error on that turn.

15. **`cladefsctl mount` silently drops `--timeout` / `CLADEFSCTL_TIMEOUT`** *(folded into **`board 10549`**)*
    - **Location:** [`crates/cladefs/src/bin/cladefsctl.rs:833-837`](../../crates/cladefs/src/bin/cladefsctl.rs), [`crates/cladefs/src/fuse/control.rs:409`](../../crates/cladefs/src/fuse/control.rs)
    - **Verified defect:** Mount subcommands dispatch before constructing the deadline-aware daemon client, and `fuse::control::Client` accepts no timeout parameter.

16. **Unverified Azure Key Vault HTTP refusal/revocation mapping** *(filed: **`board 10577`**; cross-linked with `board 10543`)*
    - **Location:** [`crates/extent_keys/src/kms/azure.rs:36,796-831`](../../crates/extent_keys/src/kms/azure.rs)
    - **Verified defect:** Never tested against live Azure Key Vault; maps any unrecognized 403 (including operational identity/policy errors or empty/malformed bodies) to tenant `Revoked`, and has no version-specific outcome when unwrapping via versioned URLs.

17. **Duplicate `cell.id` bytes in HKDF DEK wrap context** *(folded into **`board 10531`**)*
    - **Location:** [`crates/bucket_cell/src/keys.rs:103-112,149-155`](../../crates/bucket_cell/src/keys.rs)
    - **Verified defect:** Both `wrapping_key` and `inherited_key` concatenate `&cell.id.to_le_bytes()` twice; pre-freeze format hygiene defect that becomes permanent once wrapped DEKs freeze.

18. **Dead validation arm in `cells::create` + silent zeroing of 21/39 fields in `control::Client::counters()`** *(dead arm skipped as minor; `Client::counters()` deleted by **`board 10549`**)*
    - **Location:** [`crates/cladefs/src/cladefsd/cells.rs:751-757`](../../crates/cladefs/src/cladefsd/cells.rs), [`crates/cladefs/src/cladefsd/control.rs:1638`](../../crates/cladefs/src/cladefsd/control.rs)
    - **Verified defects:** `match (cell.id, cell.id)` makes `(_, 0) | (0, _)` unreachable dead code; `Client::counters()` (used by `test_fs_bench.rs`) hardcodes 21 of 39 `Stats` fields to `0` because the server omits them from `GetCounters`.

## Performance, async-blocking & operational bugs

19. **Cell-backed host Fxfs (`Image::start`) runs with `barriers_enabled = false` and `atomic_commits() == false`** *(filed: **`board 10579`**)*
    - **Location:** [`crates/cladefs/src/image.rs:177`](../../crates/cladefs/src/image.rs), [`crates/cladefs/src/storage/device.rs:59`](../../crates/cladefs/src/storage/device.rs)
    - **Verified defect:** `Image::start` omits `.barriers_enabled(true)` and `OpenCellDevice` inherits `atomic_commits() == false` even though `LocalCell::commit_ordered` provides whole-commit recovery, causing host Fxfs mounts to emit redundant `JournalRecord::DataChecksums` records.

20. **Source-side `migration::hand_over` runs blocking CRC32C, marker I/O, and journal `fsync` on async Tokio control workers** *(filed: **`board 10581`**)*
    - **Location:** [`crates/cladefs/src/cladefsd/migration.rs:533-649,785`](../../crates/cladefs/src/cladefsd/migration.rs), [`crates/cladefs/src/cladefsd/control.rs:43,657`](../../crates/cladefs/src/cladefsd/control.rs)
    - **Verified defect:** Awaited directly on the 2-worker control Tokio runtime without `blocking(...)` offload (unlike the target side at `migration.rs:1403`).

21. **`Cached::read_at` and partial-page `Cached::write_at` hold `Mutex<Pages>` across blocking `O_DIRECT` disk reads** *(filed: **`board 10583`**)*
    - **Location:** [`crates/local_cell/src/pages.rs:1036-1110`](../../crates/local_cell/src/pages.rs)
    - **Verified defect:** Unlike `write_runs` (`pages.rs:879`), cache-miss reads and sub-page RMW writes perform synchronous `O_DIRECT` disk reads while holding the per-file `Mutex<Pages>`, stalling concurrent hits and write-back bookkeeping on that file.

22. **Miscellaneous verified performance/operational issues:**
    - **`extent_frame` `Keyed::Authenticated` allocates & copies `25 + stored_len` bytes per part via `.concat()`** *(filed: **`board 10553`**)* — [`crates/extent_frame/src/lib.rs:472-488`](../../crates/extent_frame/src/lib.rs).
    - **`ByBucket::of` duplicates cold KMS & `Background` Tokio runtime initialization** *(filed: **`board 10585`**)* under concurrent cold opens—and even sequentially across two buckets sharing one named KMS (`other` calls `named` before checking `self.named`) — [`crates/bucket_cell/src/bucket_kms.rs:539,924,1090`](../../crates/bucket_cell/src/bucket_kms.rs).
    - **Extra `GET <C>gc/lease` after whole-cell removal** *(skipped: minor)* when collector lease holding duration is nonzero — [`crates/bucket_cell/src/collector.rs:539,735`](../../crates/bucket_cell/src/collector.rs).
    - **`VERSIONS_MADE` has no global cap** *(skipped: minor/unlikely)* and retains entries for closed cells whose versions are retired remotely without subsequent local reconciliation or local delete — [`crates/cladefs/src/host_cell.rs:587`](../../crates/cladefs/src/host_cell.rs).
    - **`otel::from_env` reads `std::env::var` and shares process-wide tracing statics** *(skipped: minor/bypassed by current `madsim` harness)* (`PROVIDER`/`ENABLED`/`TRACER`), mismatched with `doc-24` per-node observability — [`crates/cladefs/src/cladefsd/otel.rs:65-146`](../../crates/cladefs/src/cladefsd/otel.rs), [`crates/bucket_cell/src/trace.rs:72`](../../crates/bucket_cell/src/trace.rs).
