# First-principles design review, 2026-11-23 (pre-production)

Strictly read-only first-principles review of `main` at `c8faa2deb`, independently verified across all items by eight adversarial Codex `gpt-6.2-sol` (`reasoningEffort=high`) passes.
Every item or sub-claim that failed source verification has been removed; only verified simplifications remain below.
Verified concrete bugs discovered during the same review are recorded separately in [`2026-11-23-first-principles-bugs.md`](2026-11-23-first-principles-bugs.md) before any board filing.

**Pre-production timing:** As of `c8faa2deb`, `formats/ephemeral-host/2` is the sole frozen golden corpus (`board 10048`).
All other format families under `board 10033` (`doc-28`)—bucket layout, extent frames, KMS wrapped keys, cell directories, replica directories, Fxfs, and block devices—are still unfrozen, making now the last clean window for format-simplifying deletions.

## Settled constraints held constant

- Guest-owned Fxfs in the guest Linux kernel over a virtio extent store + per-page copy-on-write DAX on sealed extents (`doc-2`, `doc-13`, 2026-11-04 decisions 1 & 3).
- One `cladefsd` per host with per-tenant `memfd` arenas, one governed memory and disk budget, and `O_DIRECT` / `F_NOCACHE` bypassing the host OS page cache (`TASK-433`, `doc-22`).
- Object storage (S3 / GCS / Azure) as durable home, local disk as WAL + part cache, keyless `cladefs-gc` as sole deleter, and writers compacting (`doc-14`, `doc-27`).
- Multi-region automatic byte-for-byte mirroring (`doc-23`), host-local ephemeral cells with live migration (`doc-25`), and envelope encryption at rest with revocable BYOK (`doc-16`).
- Already landed and excluded: `doc-26` (part-slab arenas replacing `physmem`, arena-scoped quarantine, VMM-local CoW), `doc-27` steps 1–3 (writer relocations, moves deleted, keyless collector), `board 8246` (Fxfs cladefs-owned), and `boards 6011/6014/6017/6020/6023/6026/6923/6926/6929/7537`.
  (`board 6220`, `doc-27` step 4 single-slot heads, is already designed and `ready` on the board.)

## Verified simplification map

| # | Board | Verified Opportunity | Area | Verified Scope / Mass | Key Tradeoff / Gate |
|---|---|---|---|---:|---|
| 1 | `board 10531` | **Pre-freeze format & schema surgery** (retire positional `bincode 1.3` outside Fxfs; replace KV `store` parser; unify AWS `fxka` onto `real.rs`; clean duplicate HKDF `cell.id`) | `bucket_cell`, `local_cell`, `extent_frame`, `extent_keys` | 11 positional `bincode` types, ~100-line `store` codec, AWS header framing, HKDF context; prevents permanent `Vn→Vn+1` struct cloning | Land `board 6220` first; benchmark `prost`/JSON on head swaps, WAL `Held` records & checkpoints before `board 10033` freezes them |
| 2 | `board 10533` | **Delete frozen live-read-only followers (`doc-8`)** (dedicated crates, specs, virtio opcodes, guest VFS/DAX hooks, follower-only `Views` filtering) | `follower*`, `fxfs`, `local_cell`, `virtio_extent`, `guest/`, `specs/follower` | **1,554** standalone prod + **5,994** standalone test/sim + **818** TLA+/cfg + mixed-file hooks (3 crates, 4 virtio opcodes, 6 VFS tables, `fuchsia-async/shuttle`) | Reverses `doc-8:20` ("keep working and tested"); must keep `CellTable::Open::Followed` (attached bases/control reuse) and `LocalCell::Kept` |
| 3 | `board 10535` | **Drop unused Fxfs `ExtentMode::Cow` data checksums & unused file overwrite/prealloc APIs before Fxfs freezes** | `fxfs`, `fxfs-posix` | Eliminates Fletcher64 CPU on barriered file writes, LSM checksum bloat, **1.75 MiB** (448-block) extent cap, `allocated_ranges.rs` (175/207), `write_once.rs` (50/60), `ExtentMode` variants | Must preserve missing-extent errors (do not map to `Raw`) and keep `RecordedFlush`/`settle_replay`/`Discard` (still live in barriered mode); wire host `barriers_enabled = true` (`board 10579`) |
| 4 | `board 10537` | **Delete "own extents" (`large_extent` ≥ 4 MiB)** — every extent lives in a segment | `local_cell`, `extent_frame`, `bucket_cell`, `cladefs` | 208 symbol lines across 29 src files + 36 across 11 test files; deletes `open-extents/` & `extents/`, 64 MiB lock-held `seal_own`, sole selector of `Runs::Synced`, odd replica logs (`own_of`/`own_frame`), `Kind::Extent`, `Seal::Own` | Handle 64 MiB extents under 64 MiB upload config in `relocations.rs:128`; benchmark compaction & spanning-commit behavior before `board 10033` freezes `Kind::Extent` and odd replica logs |
| 5 | `board 10539` | **Delete dead Fxfs on-disk features before freeze** (`fxfs-unicode*` casefolding, `project_id` quotas, `image_builder_mode`; V57 dual encoding in `board 10527`) | `fxfs`, `fxfs-unicode*` | **5,921** standalone non-test + **373** test lines (4 workspace crates incl. 4,607 generated table lines in guest archive, `tea_hash.rs`, `project_id.rs`) + mixed-file hooks | Pre-freeze Fxfs format change; gives up `FS_CASEFOLD_FL` & project quotas until added in a future version; coordinate V57 layer refusal with `board 10527` (keep `num_data_blocks == 0`) |
| 6 | `board 10541` | **Delete `SplittableBuffer`, Fuchsia transfer `BufferAllocator`/`storage_ptr_slice`, no-op trace shims, `storage_xts`, and dead `fuchsia-async`/`sync` modules** | `storage_device`, `storage_ptr_slice`, `storage_trace`, `fxfs_trace*`, `storage_xts`, `fuchsia-async`/`sync` | **3,979** standalone prod + **2,107** test lines across **5 workspace crates** (`splittable_buffer.rs` 231/197, `buffer_allocator.rs` 575/558, `buffer.rs` 632/137, `storage_ptr_slice` 799/180, `storage_trace` 226/85, `fxfs_trace` 55/0, `fxfs_trace_macros` 404/0, `storage_xts` 384/635, `net/` 60/99, `epoch.rs` 349/209, `detect_lock_cycles` ~45) | Preserve guest DMA alignment/backpressure (aligned buffer + byte semaphore) and `O_DIRECT` alignment; benchmark `aws_lc_sys::EVP_aes_256_xts` in-place throughput & 16B–16MiB limits |
| 7 | `board 10543` | **Targeted KMS cleanup** (1 shared real Tokio runtime instead of 4 per-backend threads; quarantine unverified `azure.rs`; skip `CachingKms` pre-wrap pooling under `BucketKms`; optionally gate `LocalKms`) | `extent_keys`, `bucket_cell` | `azure.rs` (839/498), 3–4 redundant Tokio worker threads (`background.rs` 69), `LocalKms` (422/201, optional), pool skip for `BucketKms` | Keep real Tokio boundary outside `madsim`; keep `CachingKms` cell-KEK model for external BYOK KMSes (`doc-16`); `LocalKms` removal requires updating `operating-a-host.md` & `fork-bench.rs` |
| 8 | `board 10545` | **Delete mark-only GC (`marks.rs`, `Mode::MarkOnly`, `ObjectBucket` read-path hooks), dead `InheritedStates`/`Remembered::records`, and optionally feature-gate `faults.rs`** | `bucket_cell` | `marks.rs` (251/131) + `object_bucket`/`collector`/`sweep`/`cladefs-gc` mark hooks + `Kind::{Marking, Marks}`; dead `InheritedStates` & `Remembered::records`; `faults.rs` (606/91, feature-gated) | Pre-production clean break avoids pinned old marks; keep `recovery.rs::Layered` (live for `recover_ats`); soak/bench scripts must enable `faults` feature if gated |
| 9 | `board 10547` | **Local storage engine cleanup**: delete redundant `File::{read_cached, sync_cached}`, unify freshly replicated WAL `Runs::Held` encoding, collapse `HostDir`/`MemDir` wrapper boilerplate | `local_cell` | 14 prod `read_cached` + 4 `sync_cached` sites; `ReplicaLog` re-encoding on freshly replicated even streams; 3-layer `Metered<CachedDir<DiskDir\|MemDisk>>` wrappers | Replicated `Runs::Held` must track logical end across spare reuse, retain logs until catch-up ends, and budget bulk flush disk/RAM; `CellDir` must keep rename/link cache identity & Shuttle/sim hooks |
| 10 | `board 10549` | **Control-plane, host FUSE & observability cleanup**: delete blocking gRPC `Client` wrappers, shrink unbudgeted `WindowChanges` deque, drop unused `Image::{delete,snapshot}_volume`, optionally excise `/z/tracez` and (product-gated) host FUSE | `cladefs`, `mount.proto`, `go/` | Blocking clients (610–662 prod LOC), `WindowChanges` (65,536 lazy entries ≈ 4–4.5 MiB/VM unbudgeted), `/z/tracez` (750 physical / 560 code prod LOC, 0 script/test callers); product-gated host FUSE (**3,431 prod LOC**) | Preserve `dax-refusals.py` initial refusal line; keep `cladefsctl` offline mode (210 LOC, documented in `README.md` & `operating-a-host.md`) and `CLADEFSD_STATS` unless benchmark scripts migrate |
| 11 | `board 10551` | **Replace 79 `node_local!` invocations (82 node-local statics) with explicit subsystem context handles** | `node_local`, `cladefs`, `local_cell`, `bucket_cell` | `crates/node_local` (272/254), 82 node-local statics across 36 files, `madsim` `Box::leak` & 1s simulated `DRAINED` sleep, `process-wide-static` lint | Use resource-specific handles in `local_cell`/`bucket_cell` (below `cladefs`), break `slabs` `&'static Node` cycle; process-wide metrics/tracing statics are separate |
| 12 | `board 10553` | **Eliminate per-part `25 + stored_len` allocation & `.concat()` copy in `extent_frame` `Keyed::Authenticated`** | `extent_frame` | `crates/extent_frame/src/lib.rs:472-488` hot-path allocation on every authenticated part | Switch to incremental MAC slice updates preserving byte-for-byte compatibility |

---

## Detailed Verified Findings

### 1. Pre-Freeze Format & Schema Surgery (Before `board 10033` Locks Formats)

- **The problem:**
  - Only `formats/ephemeral-host/2` is frozen today ([`scripts/format-freeze.py:93`](../../scripts/format-freeze.py), [`crates/cladefs/src/ephemeral_host.rs:58`](../../crates/cladefs/src/ephemeral_host.rs)).
  - Eleven unfrozen metadata types (`Head`, `Identity`, `Registry`, `CollectorLease`, `Reference`, `Retired`, `Mirror`, `State`, `Footer`, `TableFooter`, `LogRecord`) use positional, tagless `bincode 1.3.3` ([`crates/bucket_cell/src/layout.rs:1149`](../../crates/bucket_cell/src/layout.rs), [`crates/extent_frame/src/segment.rs:76`](../../crates/extent_frame/src/segment.rs), [`crates/extent_frame/src/table.rs:127`](../../crates/extent_frame/src/table.rs), [`crates/local_cell/src/layout.rs:493`](../../crates/local_cell/src/layout.rs), [`crates/local_cell/src/wal.rs:276`](../../crates/local_cell/src/wal.rs)), and `bucket_cell` mixes fixint (`layout.rs`) with varint (`checkpoint.rs:32`).
    Once frozen under `doc-28`, adding an optional field requires cloning the struct graph (`V28` → `V29`) and carrying conversion shims permanently; five fixed-width slice decoders also silently accept trailing bytes (Bug #3).
  - `local_cell` maintains a hand-rolled 100-line `store` key-value text parser and emitter ([`crates/local_cell/src/layout.rs:95-195`](../../crates/local_cell/src/layout.rs)) that ignores unknown keys and parses `ephemeral false` as `true` (Bug #10).
  - Five separate custom wrapped-key binary headers exist (`fxkr`, `fxka`, `fxkm`, `fxkw`, `fxkb`); AWS's `fxka` ([`crates/extent_keys/src/kms/aws.rs:189`](../../crates/extent_keys/src/kms/aws.rs)) duplicates outer framing already provided by `kms/real.rs:15`.
    *(Note: OpenBao's `fxkm` authenticates its exact header including tenant as Transit derivation context and is not a drop-in swap.)*
  - Both HKDF DEK derivations in [`crates/bucket_cell/src/keys.rs:103,149`](../../crates/bucket_cell/src/keys.rs) hash `&cell.id.to_le_bytes()` twice (Bug #15b).
- **The first-principles rethink:** Keep `bincode 1.3` varint isolated inside `fxfs` (which already uses `versioned_type!`).
  Before `board 10033` freezes `bucket_cell`, `local_cell`, and `extent_frame`, move cold metadata (`store`, `incarnation`, `Identity`, `Registry`, `Head`, `Reference`, `Retired`) onto versioned JSON (`#[serde(deny_unknown_fields)]`, matching `ephemeral_host.rs`) and compact metadata (`Footer`, `TableFooter`, `Checkpoint` header, `LogRecord`) onto a tagged binary schema (e.g., `prost`, currently in `crates/cladefs/Cargo.toml:112`; neither `local_cell` nor `extent_frame` is linked into the guest kernel).
  Land `board 6220` first, unify AWS `fxka` onto `real.rs` (preserving tenant encryption context, key-name check, and empty-ciphertext refusal), and fix the duplicate `cell.id` in HKDF `info`.
- **What gets deleted:** `bincode 1.3` outside `fxfs`, the custom `store` text codec (~100 lines), duplicate AWS wrapped-key framing, duplicate HKDF context bytes, future `Vn → Vn+1` metadata struct clones for additive fields, and the fixed-width trailing-bytes bug class.
- **Tradeoff / gate:** Tagged encoding still requires `doc-28` versioning for semantic changes or removed fields, and adds `prost` to the format crates.
  **Empirical gate:** benchmark `Head` swaps, WAL `Held` record flush latency, and front-coded checkpoint table decode size before freezing `#10038`/`#10040`/`#10044`.

### 2. Delete Frozen Live-Read-Only Followers (`doc-8`)

- **The problem:** Live read-only followers were frozen on 2026-11-04 ([`README.md:221`](../../README.md), [`2026-11-04-first-principles.md:143`](2026-11-04-first-principles.md)), yet stay wired through the guest kernel, virtio protocol, `storage_device`, `fxfs`, `local_cell`, and `cladefsd`:
  - Standalone crates & specs: `crates/follower`, `crates/follower_sim` (the sole workspace consumer of `fuchsia-async/shuttle` & `fuchsia-sync/shuttle`), `crates/follower_history`, [`crates/fxfs/src/follower.rs`](../../crates/fxfs/src/follower.rs), [`guest/rust/cladefs-linux/src/follow.rs`](../../guest/rust/cladefs-linux/src/follow.rs), `specs/follower/` (619 `.tla` + 199 `.cfg` = 818 lines, plus trace validation in `scripts/check-tla.sh:348`), and `guest/tests/test_cases/src/test_fxfs_guest_follow*.rs`.
  - Protocol & guest kernel hooks: virtio feature bit 5 (`VIRTIO_EXTENT_F_READ_ONLY`, [`crates/virtio_extent/src/protocol.rs:47`](../../crates/virtio_extent/src/protocol.rs)), opcodes 11–14 (`ADVANCE`, `LET_GO`, `PIN`, `UNPIN`, `protocol.rs:82-90`), six follower VFS op tables ([`guest/linux/fs/cladefs/super.c:61`](../../guest/linux/fs/cladefs/super.c)), base-page folio cap (`super.c:180`), and DAX fill-barrier hooks ([`guest/linux/fs/cladefs/dax.c:3324`](../../guest/linux/fs/cladefs/dax.c), `vfs.h:290`).
  - `OpenCell::follow` (`open_cell.rs:949`) is the sole production opener of a `LocalCell` view.
- **The first-principles rethink:** Point-in-time read-only sharing is already handled without writer coupling by local `make_version()` + O(1) fork / ephemeral cell (`doc-18`, `doc-25`) and attached bases (`doc-10`).
  Ordinary read-only mounts use `SB_RDONLY` independently of `follows` (`super.c:3656`).
- **What gets deleted:** **1,554** standalone production lines + **5,994** standalone test/simulation lines + **818** TLA+/cfg lines across 3 workspace crates (`follower`, `follower_sim`, `follower_history`) and dedicated modules, plus mixed-file follower hooks, 4 virtio opcodes, 6 kernel VFS tables, follower-only `Views` filtering/cutoff, and `fuchsia-async/src/runtime/portable/shuttle.rs` (317 prod lines).
  - *Boundary preserved:* Do **not** delete `CellTable::Open::Followed` / `Instance` / `retired` / `take_over` (actively used by attached bases at [`crates/cladefs/src/cladefsd/cells.rs:557`](../../crates/cladefs/src/cladefsd/cells.rs), control/sync reuse, and writer teardown) or `LocalCell::Kept` retention (still needed for commit/ack/ephemeral checkpointing).
- **Tradeoff / gate:** Product decision reversing `doc-8:20` ("keep working and tested"): confirm no customer requires live cross-VM read-only mounts of an actively written disk.
  Virtio opcodes 11–14 can remain reserved.

### 3. Drop Unused Fxfs `ExtentMode::Cow` Data Checksums & Unused Overwrite/Prealloc APIs Before Freeze

- **The problem:**
  - [`crates/fxfs/src/object_store/store_object_handle.rs:355`](../../crates/fxfs/src/object_store/store_object_handle.rs) computes Fletcher64 per filesystem block whenever `!skip_checksums`, **even when `barriers_enabled = true`**, and persists `ExtentMode::Cow(Checksums)` in LSM extent records.
    Zero production read or fsck paths verify file data against `ExtentMode::Cow` checksums (`JournalRecord::DataChecksums` is separate).
    That checksum vector is also the stated reason `max_extent_size_for_block_size` caps single allocations at **448 blocks = 1,835,008 bytes (1.75 MiB)** ([`crates/fxfs/src/object_store/allocator.rs:635`](../../crates/fxfs/src/object_store/allocator.rs)).
  - Zero direct production callers exist across `guest/`, `crates/cladefs`, `crates/fxfs-posix`, and `crates/fxfs` for `DataObjectHandle::{allocate, overwrite, preallocate_range}` or `StoreObjectHandle::multi_overwrite` ([`data_object_handle.rs:303,651,1034`](../../crates/fxfs/src/object_store/data_object_handle.rs), [`store_object_handle.rs:1170`](../../crates/fxfs/src/object_store/store_object_handle.rs)); `write_once.rs` (50 prod / 60 test) is reached only via `overwrite`.
- **The first-principles rethink:** Before `#10050` freezes Fxfs's format, remove `ExtentMode::Cow(Checksums)` and `ExtentMode::{Overwrite, OverwritePartial}` from Fxfs's on-disk extent schema and wire `barriers_enabled = true` on cell-backed host mounts (Bug #16).
  Keep missing-extent error semantics (do **not** collapse into `ExtentMode::Raw`, which treats missing extents as zeros at `store_object_handle.rs:887`).
- **What gets deleted:** Fletcher64 write-path hashing on file data, 8 B/4 KiB LSM metadata bloat, the 1.75 MiB extent cap (with transaction-room estimate updates), `allocated_ranges.rs` (175 prod / 207 test), `write_once.rs` (50 / 60), unused overwrite/prealloc APIs, and `overwrite_ranges` handle/fsck/snapshot wiring once the format drops `Overwrite*`.
  - *Boundary preserved:* Keep `JournalRecord::{Discard, DidFlushDevice}`, `record_device_flush`, `FreeAfter::{RecordedFlush, Settling}`, and `settle_replay` — verified reachable even with `barriers_enabled = true` (owner/volume deletion schedules `RecordedFlush` at [`extent_table.rs:680`](../../crates/fxfs/src/object_store/allocator/extent_table.rs), and `settle_replay` handles discarded allocator mutations).
- **Tradeoff / gate:** Pre-freeze Fxfs format break (refuses old V65 images with `Overwrite*` or `Cow(Checksums)`).
  Removes `fallocate(0)` in-place preallocation without zeros (which cannot work in-place on write-once extents anyway).

### 4. Delete "Own Extents" (`large_extent` ≥ 4 MiB) — Every Extent Lives in a Segment

- **The problem:** Extents ≥ 4 MiB branch into a second parallel storage engine across 4 crates (208 matching symbol lines across 29 source files + 36 across 11 test/example files):
  - Local directories `open-extents/` and `extents/`, `Packing::Own`, `Data::Own`, `OwnFiles` ([`crates/local_cell/src/layout.rs:198,360`](../../crates/local_cell/src/layout.rs), [`state.rs:868,1142`](../../crates/local_cell/src/state.rs)).
  - `seal_own` ([`crates/local_cell/src/cell.rs:3046`](../../crates/local_cell/src/cell.rs)) synchronously frames up to 64 MiB while holding both `committing` and state locks (`cell.rs:2552`), rereading earlier chunks if a later chunk compresses.
  - `make_durable` / `Syncs::holds_own()` ([`cell.rs:3863`](../../crates/local_cell/src/cell.rs), [`durability.rs:273`](../../crates/local_cell/src/durability.rs)) is the **sole production selector of `Runs::Synced`**.
  - Odd replica logs `(segment << 1) | 1` with a bespoke 24-byte `own_frame` format, odd-before-even ordering, and directory marker seed ([`replicate.rs:159,672`](../../crates/local_cell/src/replicate.rs), [`replica.rs:52,334,492`](../../crates/local_cell/src/replica.rs)).
  - Bucket `Kind::Extent`, `Contents::own`, `Seal::Own`, pre-segment upload ordering ([`crates/bucket_cell/src/writer.rs:348`](../../crates/bucket_cell/src/writer.rs)), and collector orphan rules ([`collector.rs:1524,1741`](../../crates/bucket_cell/src/collector.rs)).
  - Ephemeral cells already set `large_extent = u64::MAX` ([`cell/ephemeral.rs:362`](../../crates/local_cell/src/cell/ephemeral.rs)), and `segment_limit = 32 + 64 = 96 MiB` ([`cell.rs:148`](../../crates/local_cell/src/cell.rs)) already accommodates a 64 MiB extent.
- **The first-principles rethink:** Store every extent up to `max_extent` (64 MiB) in segments.
  Because `extent_frame` chunks segments into 1 MiB parts, range reads fetch the exact same 1 MiB parts from S3 and the part cache.
  Before `board 10033` freezes `Kind::Extent` and odd replica logs, retire the own-extent split outright (optionally closing the open segment early before a ≥ 16 MiB extent if compaction isolation is needed).
- **What gets deleted:** `open-extents/` & `extents/`, `OwnFiles`, `seal_own`/`write_own` 64 MiB commit-lock stall, `Runs::Synced`, odd replica logs (`own_of`/`own_frame`), `Kind::Extent`, `Seal::Own`, and Bug #13 (`CellLogSource` own-extent truncation).
- **Tradeoff / gate:** **Design + empirical gate:** (1) `relocations.rs:128` caps each relocation round at 1/4 of upload memory and stops at the first extent exceeding the remainder — a 64 MiB extent in a segment can stall a round under a 64 MiB upload-memory config unless handled; (2) check `CLADEFS_SEAL_STATS`, spanning-commit exposure (`dead-ends/framer-orders-spanning-commit-enders.md`), and relocation write amplification on bulk-load/pgbench before `#10038`/`#10044`/`#10046` freeze.

### 5. Delete Dead Fxfs On-Disk Features Before Format Freeze

- **The problem:** Post-`board 8246` and before `#10050` freezes Fxfs, four Fuchsia features remain without production callers:
  1. **Unicode 12.1.0 casefolding:** zero production calls to `set_casefold` (10 test sites), Linux flag mask does not expose casefolding ([`guest/linux/fs/cladefs/super.c:87`](../../guest/linux/fs/cladefs/super.c)), yet 4 workspace crates—`fxfs-unicode` (426/250), `fxfs-unicode-gen` (4,607/0, linked into the guest kernel archive via `fxfs`), `fxfs-unicode-gen-builder` (385/0), `fxfs-unicode-types` (31/0)—plus `tea_hash.rs` (73) and on-disk `CasefoldChild`/`LegacyCasefoldChild`/`DirType` remain wired into lookup, key construction, and fsck.
     Also eliminates open bug `board 5984`.
  2. **`project_id` quotas:** zero in-repo calls to all 7 project-management methods and Linux ioctl refuses project IDs (`super.c:929`), yet [`project_id.rs`](../../crates/fxfs/src/object_store/project_id.rs) (399/123) remains serialized into every object (`object_record.rs:649`), accounting, merge, and fsck.
  3. **`image_builder_mode`:** zero production callers (all 7 `.image_builder_mode(true)` calls are in `fxfs` tests at `filesystem.rs:1239`, `journal.rs:3087`).
  4. **V57 dual encoding:** `EARLIEST_SUPPORTED_VERSION == LATEST_VERSION == V65` (`serialized_types/types.rs:53`), zero production V57 writers, yet `LayerData::open` (`persistent_layer.rs:751`) checks only `version <= LATEST_VERSION`, leaving old V57 reader branches (`persistent_layer.rs:391`) reachable on crafted layers.
- **The first-principles rethink:** Take one clean pre-freeze Fxfs format version removing casefolding, `project_id`, `image_builder_mode`, and V57 encoding (adding a lower-bound version check at `LayerData::open`, while keeping the valid `num_data_blocks == 0` arm at `persistent_layer.rs:600`).
- **What gets deleted:** **5,921** standalone non-test lines + **373** test lines across 4 workspace crates (`fxfs-unicode*`), `tea_hash.rs`, `project_id.rs`, `scripts/generate-unicode-tables.sh`, `LICENSE-UNICODE`, plus mixed-file hooks and 4 dead on-disk schema variants.
- **Tradeoff / gate:** Permanently gives up Linux `FS_CASEFOLD_FL` and project-ID quotas until added in a future versioned `doc-28` Fxfs revision.

### 6. Delete `SplittableBuffer`, Fuchsia Transfer `BufferAllocator`/`storage_ptr_slice`, No-Op Trace Shims, `storage_xts`, and Dead `fuchsia-async`/`sync` Modules

- **The problem:**
  1. [`crates/storage_device/src/splittable_buffer.rs`](../../crates/storage_device/src/splittable_buffer.rs) (**231 prod / 197 test**): zero callers outside itself.
  2. [`buffer_allocator.rs`](../../crates/storage_device/src/buffer_allocator.rs) (**575 / 558**) + [`buffer.rs`](../../crates/storage_device/src/buffer.rs) (**632 / 137**) + `crates/storage_ptr_slice` (**799 / 180**): `BufferSource::is_trusted()` always returns `true` (`buffer_allocator.rs:92`).
     `OpenCellDevice` and `DaemonDevice` already convert buffers to plain slices (`storage/device.rs:94`, `cladefsd/device.rs:62`), and guest virtio DMA (`driver.c:270, 484`, `device.c:93`) already handles both `kmalloc` and `vmalloc` slices.
  3. `storage_trace` (**226 / 85**) + `fxfs_trace` (**55 / 0**) + `fxfs_trace_macros` (**404 / 0**, proc-macro): emit zero events in all current workspace and guest configurations, while still type-checking args and wrapping async functions in identity future adapters (`fxfs_trace_macros/src/lib.rs:232`).
  4. `crates/storage_xts` (**384 / 635**): sole direct caller is [`crates/extent_keys/src/xts.rs:25`](../../crates/extent_keys/src/xts.rs) (host-only, not in guest), while `extent_keys` already links `aws-lc-rs` and tests against `aws_lc_sys::EVP_aes_256_xts` (`xts.rs:180`).
  5. Dead modules in `fuchsia-async` and `fuchsia-sync`: `net/` (**60 / 99**, 0 external callers), `runtime/epoch.rs` (**349 / 209**, 0 external callers), and `detect_lock_cycles` (~45 prod; never enabled and `tracing_mutex` is absent from `Cargo.toml`).
     *(Keep `fuchsia-async` core — it is the 4-target seam for `tokio`, `madsim`, and `linux-rt`.
     `portable/shuttle.rs` [317 lines] stays live until Deletion #2 removes `follower_sim`.)*
- **The first-principles rethink:** Delete `splittable_buffer.rs`, the 3 trace crates, and the dead `fuchsia-async`/`sync` modules immediately; replace `BufferAllocator`/`Buffer`/`storage_ptr_slice` with `&[u8]`/`&mut [u8]` + a small aligned buffer helper (preserving `O_DIRECT` fast-path alignment and an optional byte semaphore for transfer backpressure) and move Fxfs checksum/Bloom-filter callers off `PtrByteSlice`; switch `extent_keys::xts` to `aws_lc_sys::EVP_aes_256_xts` (dropping `aes`/`cipher`).
- **What gets deleted:** **3,979 standalone prod + 2,107 test lines** across **5 workspace crates** (`storage_ptr_slice`, `storage_trace`, `fxfs_trace`, `fxfs_trace_macros`, `storage_xts`) + the fixed 16 MiB transfer pool.
- **Tradeoff / gate:** **Empirical gate for `storage_xts`:** benchmark in-place 4 KiB sector throughput of `EVP_aes_256_xts` (reusing `EVP_CIPHER_CTX`, preserving LE tweak, zeroization, and AWS-LC's 16 B–16 MiB unit limits) on x86-64 VAES-512 and arm64 against `docs/measurements/ubu1-burst-writes-2026-11-17.md`.
  Verify guest `GFP_NOFS` allocation latency and host `O_DIRECT` alignment without extra copies.

### 7. Targeted Encryption & KMS Cleanup

- **The problem:**
  - Each AWS, GCP, Azure, and OpenBao backend instance spawns its own dedicated OS thread + real Tokio runtime via [`crates/extent_keys/src/kms/background.rs:5`](../../crates/extent_keys/src/kms/background.rs) (69 lines + 4 constructors).
    While keeping real KMS HTTP on real Tokio outside `madsim` is intentional (`Cargo.toml:104`, `extent_keys/Cargo.toml:50`), spawning one dedicated runtime per backend instance is unnecessary (and compounds Bug #20a).
  - [`crates/extent_keys/src/kms/azure.rs`](../../crates/extent_keys/src/kms/azure.rs) (**839 prod / 498 test**) explicitly documents at line 36 that its HTTP error/revocation mapping has never been verified against live Azure Key Vault (Bug #15a).
  - `CachingKms` pre-wrap pooling (`crates/bucket_cell/src/keys.rs:502,604,852`) runs even when backed by `BucketKms`, which already holds the plaintext tenant KEK for 60s and wraps locally in ~1 µs (`bucket_kms.rs:58,238`).
    *(Note: for external BYOK KMSes, `doc-16` prohibits exporting tenant KEKs to hosts, so external KMSes must keep per-cell KMS wrapping.)*
  - `extent_keys/src/kms/local.rs` (**422 prod / 201 test**, `fxkw`) is a test/dev fake reachable in release builds (`kms/mod.rs:134`, `trust.rs:126`).
- **The first-principles rethink:** Replace per-instance `Background` runtimes with one shared real-Tokio runtime (preserving connection-task lifetime and cancellation); remove or quarantine unverified `azure.rs` until live Azure Key Vault verification exists (Azure deployments use `BucketKms` in the meantime); bypass `CachingKms` pre-wrap pooling for `BucketKms`; optionally gate `LocalKms` behind a dev/test feature.
- **What gets deleted:** Unverified `azure.rs` (839 prod / 498 test), per-backend Tokio worker threads, `BucketKms` pre-wrap pool overhead, and optionally `LocalKms` from production binaries (422 prod).
- **Tradeoff / gate:** Removing `LocalKms` from release builds requires updating `docs/operating-a-host.md:198` and `crates/cladefs-examples/examples/fork-bench.rs:36`.
  Keeping real KMS HTTP on one shared real-Tokio runtime preserves `madsim` isolation and `2b2fb067a`'s connection-lifetime semantics.

### 8. Delete Mark-Only GC (`marks.rs`), Dead `InheritedStates`/`Remembered::records`, and Feature-Gate `faults.rs`

- **The problem:**
  - Mark-only GC (`TASK-264`: [`crates/bucket_cell/src/marks.rs`](../../crates/bucket_cell/src/marks.rs) 251 prod / 131 test, `Kind::{Marking, Marks}`, `Mode::MarkOnly`) has one production entrypoint (`--mark-only`), yet wires periodic `HEAD gc/marking` watch hooks into ordinary `ObjectBucket` GET/ranged-GET/HEAD/LIST paths (`object_bucket.rs:877,1335,1410`) even in buckets that have never been marked.
    After `doc-27` made `cladefs-gc` keyless and non-moving, `--dry-run` + structured logging + `Bucket.tla` + madsim cover GC validation without mutating the bucket or hooking the read path.
  - Post-`doc-20`, [`collector.rs:1061,1407,1543`](../../crates/bucket_cell/src/collector.rs) still maintains `Remembered::records` as a `BTreeMap<CellId, Head>` holding ≤ 1 entry and constructs a fresh `InheritedStates` per loop iteration, calling `add` once and consuming it (its `Arc::ptr_eq` cross-sibling merge is unreachable).
    *(Note: `recovery.rs::Layered` is **kept** — it is live for multi-version single-cell `recover_ats`.)*
  - [`crates/bucket_cell/src/faults.rs`](../../crates/bucket_cell/src/faults.rs) (**606 prod / 91 test**) is compiled unconditionally into release binaries and checked on URL bucket open (`object_bucket.rs:1135`).
- **The first-principles rethink:** Delete `marks.rs`, `Mode::MarkOnly`, `Kind::{Marking, Marks}`, and all `ObjectBucket` mark hooks pre-production (no production buckets hold old marks that could pin dead cells); collapse `Remembered::records` to `Option<Head>` and delete `InheritedStates`; optionally gate `faults.rs` behind a Cargo feature.
- **What gets deleted:** `marks.rs` (251 / 131) + hooks across `object_bucket.rs`, `collector.rs`, `sweep.rs`, `cladefs-gc.rs`, `layout.rs`; 2 bucket object kinds (`Marking`, `Marks`); `InheritedStates` + multi-vdisk map scaffolding; and optionally 606 prod LOC of fault injection from release builds.
- **Tradeoff / gate:** Production shadow GC uses `--dry-run` logs rather than in-bucket `gc/marking`.
  If `faults.rs` is feature-gated, `scripts/soak-host.sh` and benchmark builds must enable that feature.

### 9. Local Storage Engine Cleanup (`File` Dead Methods, Replicated WAL `Runs::Held`, `Dir` Wrappers)

- **The problem:**
  - All 6 production `local_cell::File` implementations alias or forward `read_cached` → `read_at` and `sync_cached` → `sync` (`dir.rs`, `pages.rs:1071`, `raw.rs:178`, `cached.rs:254`, `metered.rs:211`), with 14 production `read_cached` and 4 `sync_cached` call sites.
  - On replicated cells, `make_durable` writes `Runs::Checked` locally (> 256 KiB) while replication requires `Runs::Held`, forcing `LocalCell::replicate` (`cell.rs:3655`) and `ReplicaLog` (`wal.rs:579`) to re-read/re-encode and forcing `CellLogSource::read` (`cell.rs:284`) to decode, decrypt, and XTS-re-encrypt framed segments for lagging peers.
  - `HostDir = Metered<CachedDir<DiskDir>>` and `MemDir = Metered<CachedDir<MemDisk>>` wrap 3 directory layers and monomorphize `local_cell` over `<D: Dir>` / `<F: File>`.
- **The first-principles rethink:**
  1. Delete `read_cached` and `sync_cached` from `trait File` and update the 18 call sites.
  2. Write `Runs::Held` into freshly replicated local segment logs so the valid prefix matches the even replica stream byte-for-byte, eliminating `ReplicaLog` re-encoding on freshly replicated segments (while preserving logical-end tracking across reused spares, retaining logs until catch-up ends, and preserving odd streams until Deletion #4 removes own extents).
  3. Collapse `Metered<CachedDir<DiskDir | MemDisk>>` into a concrete `CellDir` holding `Option<Footprint>` and `Arc<PageCache>` (preserving per-file cache identity across rename/link, crash semantics, and Shuttle/sim fault hooks).
- **What gets deleted:** 2 redundant `File` trait methods across 6 impls, `ReplicaLog` re-encoding + `CellLogSource` decrypt/re-encrypt bridge on freshly replicated even streams, and `<D: Dir>` / `<F: File>` wrapper boilerplate across `local_cell`.
- **Tradeoff / gate:** Writing `Runs::Held` locally on bulk replicated flushes (> 256 KiB) temporarily duplicates unacknowledged data on local NVMe and must be accounted for in writer disk/memory budgets (benchmark on replicated bulk-load).
  *(Note: in-place `Encryption::Sectors` + upload-time compression was **removed** — it fails `dead-ends/removing-see-ahead-and-held-parts.md`'s reopen condition and breaks `Cache::adopt`; `on_disk.rs`/`in_the_clear` were also **removed** from deletion due to live guest encryption-audit tests.)*

### 10. Control-Plane, Host FUSE & Observability Cleanup

- **The problem:**
  - Two hand-written blocking gRPC `Client` wrappers—[`crates/cladefs/src/cladefsd/control.rs:1162`](../../crates/cladefs/src/cladefsd/control.rs) (542–594 prod LOC) and [`crates/cladefs/src/fuse/control.rs:358`](../../crates/cladefs/src/fuse/control.rs) (68 prod LOC)—each spin up a private current-thread Tokio runtime for **one** production caller (`cladefsctl`), and `Client::counters()` silently zeroes 21 of 39 `Stats` fields (`control.rs:1638`, 2 call sites in `test_fs_bench.rs`).
  - `OpenCell`'s `WindowChanges` deque ([`crates/cladefs/src/open_cell.rs:315`](../../crates/cladefs/src/open_cell.rs)) lazily grows to **65,536 entries** (~4–4.5 MiB per open VM cell, outside `governed_bytes()`), while `scripts/dax-refusals.py:27` only parses the initial refusal line.
  - `Image::delete_volume` and `Image::snapshot_volume` ([`crates/cladefs/src/image.rs:191`](../../crates/cladefs/src/image.rs)) have zero in-tree production callers.
  - `/z/tracez` ([`zpages/tracez.rs`](../../crates/cladefs/src/cladefsd/zpages/tracez.rs) + `page.rs`: **750 physical / 560 code prod lines**) has zero callers in `scripts/` or `guest/tests/`.
  - Broad host FUSE stack (`fuse/*.rs`, `cladefs-mount`, `cladefsd/mount.rs`: **3,431 prod lines**) runs multi-tenant FUSE inside `cladefsd` while bypassing the extent cache (`dead-ends/host-device-reads-through-extent-cache.md`).
- **The first-principles rethink:** Delete both blocking gRPC `Client` wrappers (have `cladefsctl` call tonic async directly, matching `go/cladefsd/v1/client.go`, which also fixes Bug #22); cap `WindowChanges` to a small debug ring (or gate it) while keeping the refusal log line; remove unused `Image::{delete,snapshot}_volume`; optionally remove `/z/tracez` if OTLP + `/metrics` + `/z/pprof` suffice; and **product-gated**: excise host FUSE from `cladefsd` if production runs VMs only.
- **What gets deleted:** 610–662 prod LOC of blocking gRPC wrappers, up to ~4–4.5 MiB/VM of unbudgeted daemon heap, 2 unused `Image` APIs, optionally 750 lines of `/z/tracez`, and (if VM-only) 3,431 prod LOC of host FUSE.
- **Tradeoff / gate:** Keep `cladefsctl`'s offline mode (only 210 lines and documented in `README.md:228` & `operating-a-host.md:116`), `Image::{create,open}_volume` (used by `Filesystem::start` for `"default"`), FUSE `Shape::One` (if `cladefs-mount` is kept), and `CLADEFSD_STATS` / `GetStats` unless benchmark and guest test suites are migrated to `/metrics`.

### 11. Replace 79 `node_local!` Invocations (82 Statics) with Explicit Subsystem Handles

- **The problem:** Across **36 files**, 79 `node_local!` invocations (82 node-local statics including 2 `drain::Work::new` + 1 test static) require `crates/node_local` (272 prod / 254 test), `Box::leak` under `cfg(madsim)` ([`node_local/src/lib.rs:104`](../../crates/node_local/src/lib.rs)), a hardcoded 1s simulated `DRAINED` sleep (`lib.rs:201`), and `scripts/rust-rules.py`'s `process-wide-static` lint.
- **The first-principles rethink:** Pass explicit resource handles by subsystem (`PageCache` already injects via `HostDir::on`, `local_cell`/`bucket_cell` sit below `cladefs` and take resource-specific handles rather than `Daemon`, and `slabs` breaks its `&'static Node` cycle).
- **What gets deleted:** `crates/node_local` (526 LOC), 82 node-local statics, `Box::leak`, the 1s simulated kill sleep, and the `process-wide-static` lint.
- **Tradeoff / gate:** Mechanical plumbing across 36 files; best scheduled after the pre-freeze format work (#1–#5).
  Process-wide metrics/tracing statics are outside `node_local!` and require separate per-node plumbing if needed under `madsim`.

---

## Audited and Kept (Verified Not to Delete)

- **`crates/bucket_cell/src/objectid.rs` (140 prod LOC):** Keep while `ExtentId.cell` packs a 16-bit bucket number + 48-bit ID (uniform 48-bit random IDs reach **0.1775%** collision at 1M and **16.2753%** at 10M allocations per bucket).
- **`local_cell::sim` vs. `tests/madsim.rs` vs. `guest/sim`:** Keep all three — genuinely complementary oracles and fault surfaces (`local_cell::sim` is `#[cfg(test)]`).
- **`guest/rust/std` (11,259 LOC: 8,426 mechanically imported + 2,833 hand-written):** Keep — porting Fxfs + deps to `no_std` is a false deletion.
  *(Only `process.rs` and `sync/mpsc.rs` lacked verified mounted-guest callers; `os.rs`, `backtrace.rs`, `fs.rs`, `path.rs`, and `env.rs` all have live runtime or compile-time consumers.)*
- **`crates/block_device`, `crates/sqlite_cladefs`, `crates/fxfs-automount`:** Clean boundaries with low core coupling (`BlockDevice::open_mapped` has 1 non-test caller, `sqlite_cladefs`, while `BlockDevice` itself powers VM memory snapshots).
- **Mirroring (`crates/bucket_cell/src/mirror.rs` + `delete_if`), ephemeral live migration (`cladefsd/migration.rs`), Fxfs `root_parent_store`, Fxfs `allocator.tree` range schema, `cladefsd` DAX `ptes`/`STAGE_MAPPED`, and kernel patches `0010`–`0013`:** Audited and **retained** — adversarial verification found real protocol, ordering, recovery, or `doc-23`/`doc-25`/ext4-DAX invariants that the proposed deletions would break.
  *(Patch `0007` [62 LOC] is pure diagnostics and optional; `0012` is unused on cladefs's own `dax.c` path but reachable on ext4 DAX.)*
