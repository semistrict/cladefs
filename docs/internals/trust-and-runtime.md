# Trust Boundaries, Memory Budget, and Runtime Rules

## Trust boundaries: check untrusted input once, where it enters

The user's rule (2026-11-21, board 5702).
These are untrusted, whoever made them: a VM process's requests (the extent daemon's wire, `cladefsd::codec`); a guest's virtio chains (the VMM, `virtio_extent`); a peer's replica logs, migration files and parts; what the host's own disk holds when read back (logs, frames, descriptions, journals), and a bucket's objects before their MACs are checked; an image's layers; a snapshot's state; and, in the guest, a disk image or a shared version another tenant may have crafted.
A compromised or buggy sender must never panic, wrap, hang or exhaust what reads them, as one daemon serves every tenant on its host.

On production hosts and in architectural design, cladefs has full root / `CAP_SYS_ADMIN` / host-kernel configuration access: only guests and jailed VM processes are untrusted.

- **Decode once, at the boundary, into values that mean something.**
  The decoder refuses (`EINVAL`, or the format's error) what means nothing: a flag its kind doesn't know (one mask per kind, checked before any handler acts), an extent of the last sequence, a range whose end is past a u64 or past the largest window, a path that leaves its directory, a size or depth past what the format allows.
  Past the decoder, code may rely on that; it never re-derives or skips the check.
- **No unchecked arithmetic or indexing on raw input.**
  A function that parses untrusted bytes reads them through a checked cursor (`local_cell::untrusted::Cursor`, or `get`, `split_at_checked`, `checked_add`) and says so with `#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]`, so that a slip doesn't compile.
- **Bound the work an input can ask for** by the protocol's limits (the most a request returns, a path's length, a payload's size), never by what its length field fits in.
- **Generators reach the edges.**
  A hostile test's values include 0, 1, the limits and their neighbours, and `u64::MAX`, drawn as often as random ones: `any::<u64>()` alone almost never draws them.
  Its oracle checks the refusals, not only that something answered.

## No silent fallbacks to a costlier path: fail hard

The user's rule (2026-11-11): when the cheap way of doing something can't work, fail hard (refuse to start or open, return the error) so the setup gets fixed.
Never fall back, silently or with only a log line, to a way that costs vastly more: a copy where a rename failed, the bucket where a local file was meant to serve, a slow path on an unexpected error.
Check such a precondition up front where it can be checked (two directories on one filesystem, a cache usable), and treat an existing warn-and-carry-on path that degrades performance as a bug.
Found by TASK-350: the host cache's rename of uploaded WAL segments failed across filesystems (EXDEV), a warning hid it, and every read past the daemon's memory went to the bucket, ~30 ms each.

Nor fall back from an error to a value: an `Err(_)` arm that carries on, a `.ok()`, a `let _ =` on a call takes the failure for an answer, and some such answers stick (board 6908: a bucket's default head-slot count kept for good, a member's failed listing taken for an empty one, an unreadable acceptance record taken for none, which a crash then turned into a lost cell).
`scripts/rust-rules.py`'s `silent-fallback` rule finds each in cladefs's own crates' code: say on the line, or in the comment over the statement, why dropping the error is right, or let it fail.
"Not found" alone is usually an answer; an error reading what is there is not.

## Never rely on the OS page cache for substantial data: one memory budget

The user's rule (2026-11-15, TASK-433): cladefs holds what it caches in memory of its own, under one budget, which the extent daemon's governor bounds (`cladefs::cladefsd::memory`, `governor`): the extent cache's arenas, held parts, fetches' parts and tails, uploads, and the open cells' page cache (`local_cell::pages`).
The host's page cache is a second memory, counted as free by the governor, unbudgeted by cladefs, holding the same bytes again: two budgets of one memory end badly.
So every file holding a cell's data, or a cache's, is read and written bypassing it (`O_DIRECT` on Linux, `F_NOCACHE` on macOS; `bucket_cell::direct`, `local_cell::HostDir`).
What the host's page cache gave (write-behind, reads of what was just written, batching into large writes), get from `local_cell::pages`, which does it under the budget; a new data path that needs caching or buffering uses it, or a budgeted holder of its own the governor counts, never the host's.
Small metadata (a lock file, a description) may go through it; data, never.
A file system that can't bypass it fails the opening (`HostDir`, the part cache: `bucket_cell::direct::bypass` returns an error, and no read or write takes a `direct: bool`), never falling back; tests refuse it with the `direct::bypass` failpoint.
Every directory a cell opens holds its data files in the page cache (`local_cell::CachedDir`: `HostDir` in the process's, `MemDir` in a small one of its own with no flusher), so that no test, crash rounds and Shuttle schedules included, runs a cell around it.
Tests that read a cell's files behind its back write the page cache back first (`pages::shared().write_back_all()`, or a `MemDir`'s `files()`).

## Keep `fsync` minimal: do only what its guarantees require

The user's rule (2026-12-06, after board 16619): `fsync` (`VIRTIO_EXTENT_COMMIT_DIRTY` on `F_DISK`, and the FUSE/9P/NFS sync paths) does the minimum work needed to satisfy its ordering or durability guarantee, nothing else.
Keep the commit reply path limited to capturing dirty data and enforcing the requested barrier (`Ordered` copies and enqueues; stronger durability levels wait for their barrier).
Move housekeeping and non-barrier work (private-page reclaim, RSS scans, discard flushing, large-commit writeback, compaction, verification) onto background threads or tasks so it never stalls guest `fsync` replies.

## A daemon's state lives on Host/Daemon, not in statics (or say why)

madsim runs every simulated host in one process, on one thread (doc-24): a mutable `static`, a `thread_local!`'s among them, is shared by all of them, and a host's state kept in one leaks to the others and outlives the host's kill (board 5450's part cache; board 7451's replicator, whose tasks ran on the process's bucket runtime after their host was lost).
`scripts/rust-rules.py`'s `process-wide-static` rule finds each static in the crates the simulation runs: keep per-host state on an explicit `Host`/`Daemon` context instead (`bucket_cell::Host`, `local_cell::Host`, `cladefs::Host`, `cladefsd::Daemon`; board 10774, board 10962), or say over it why it is the process's (a count of the whole process's, a fact of the hardware, a pool of spare buffers, outside the simulation).

## Transient faults: a moment of trouble must not break anything for good

A host's trouble passes: its descriptors run out, its disk fills or stalls, its bucket's link drops, then they come back.
cladefs must work again then, with no restart, and say the right error meanwhile (`ENOSPC` stays `ENOSPC`).
Test that with fault windows (board 15000): `fault_injection` fails or stalls a test's system calls through seccomp (`syscalls::Injector`, the daemon's threads alone, the test's exempt), and `bucket_cell::fault_proxy` stands between a daemon and its S3 server (black-holed, reset, 5xx/429, stalled).
cladefsd's `tests::transient` is the oracle; a new path of the daemon's (a listener, a cell's I/O, a client of a service) gets a path in its `Rig`.
