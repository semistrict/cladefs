# Writers delete their own cell's dead data; the collector is the backstop

A cell's writer deletes the objects its own work made dead, after the checkpoint that made them so.
The user's direction (2026-12-17): a sweep over every cell should not be the only way garbage goes, and a cell that never has children should never need an asynchronous pass.

A VM's disk cell runs for a week and is never forked.
At a pass every 6 hours, 28 passes list it, and each would find what its writer already knew: the segments it relocated out of are dead.

It is on by default.
`[bucket].inline_cleanup = false` leaves every deletion to the collector.

## Why

- **Requests.**
  A sweep costs every cell at least one GET of its collector lease and one LIST, idle or not, and one more LIST for each 1000 objects the cell holds.
  LIST is the expensive request class; DELETE is free.
  At list prices (not measured), 120 sweeps a month over a million cells is about $580 on R2 and $650 on S3 before any cell that changed.
- **Delay.**
  What only a pass deletes stays up to 6 hours, longer when a sweep's budget stops it.
- **The writer already knows.**
  The work a pass does to find a live cell's garbage repeats what the cell's writer holds in memory.

## Where it runs

In the uploader's [relocation round](../../crates/local_cell/src/relocations.rs), which follows a checkpoint.
The round already reads the versions its state names, lists the origins other cells hold under `<C>refs/`, and recovers the state at each to choose what to relocate.
The same facts say what may be deleted ([cleanup.rs](../../crates/bucket_cell/src/cleanup.rs)).
It never runs in a commit's reply: `fsync` does no housekeeping.

If nothing would be dead even with no keeper present, and there is nothing to relocate, the round ends without a request.
A bucket that refuses listings or deletes fails no commit.
A failed delete stays a candidate and is tried again the next round; each failure is counted in a metric.

## The rule

The writer deletes only its own cell's data objects: segments, extents stored on their own, checkpoints and states (`layout::CellData`).
It never deletes a taking record, a reference or its retired mark, a reader pin, read evidence, the collector lease, or anything of another cell.

An object of those four kinds may go when all of these hold:

1. **A counted state no longer needs it.**
   No extent of that state's map is in it, and recovery from the checkpoint that state names reads past it.
   A state counts once a GET of the taking record, made after the state was written, finds the writer's taking still there.
2. **No kept origin needs it.**
   For each `at` among the versions that state names and each keeper under `<C>refs/`, listed after the state counted: neither what recovering the state at `at` reads, nor an object its extents are in.
3. **The writer wrote it, or read it when it took the cell.**
   Its candidates come from memory, not a listing, and only those the counted state covers.
   So nothing it uploaded for a state it has yet to write is ever one.
   A pass, which lists, has to infer what the head may yet name.

A pass decides these kinds by the same function (`CellDataKeep::doomed` in [collector.rs](../../crates/bucket_cell/src/collector.rs)), given different candidates.
It has to stay one function: two copies would drift, and the one that kept less would lose data.

The writer is conservative where a pass is not.
Every keeper present counts as standing: a stale reader pin, a reference of a fork given up on, one of a decommissioned host.
A listing that fails or holds a key under `refs/` nothing recognizes, an `at` at or past the state's end, or an origin that can't be recovered deletes nothing that round.
The writer only ever keeps more than a pass would.

It tracks at most `states::MAX_CLEANUP_CANDIDATES` (65,536) candidates, so that a cell's garbage can't grow its writer's memory without bound.
What overflows is left to the collector.

## Why the order makes it safe

The writer: writes its state, counts it, lists `<C>refs/`, decides, deletes.

A holder: writes its keeper, then reads the cell's trusted head and requires what it holds to be there still.

So one of two things is true of any holder.
Its check came before the writer's state, and then its keeper was written before the writer's listing, which shows it.
Or its check came after, and it sees the newer state and fails or retries.
The holders:

- a fork of a version: its reference, then the head read, which must name the version;
- an ephemeral cell: its reference, then the head read, which refuses and takes the reference back;
- a version reader: its reader pin, then the trusted name read again ([version-readers.md](version-readers.md));
- an opening at a version: its reader pin, then the head read.

A new kind of holder must do the same, or inline cleanup deletes under it.
`VersionSource` takes a hold that is not optional, so that a version can't be opened without one.

Three more facts carry the rest:

- **A late delete is harmless.**
  A data key names its epoch and segment and is written once.
  What rule 1 found dead is dead in every later state of the cell, so a delete landing after a takeover removes what nothing can name.
  This is why [lease-fenced deletes](../../dead-ends/lease-fenced-mirror-deletes.md) do not apply: they failed on keys written again.
- **A takeover cannot go back.**
  A take freezes its predecessor's epoch at the newest state it finds there (`states::freeze`), listed after its claim.
  A state the old writer counted was written before that claim, so the taker goes on from it or a later one.
- **Two deleters need no fence between them.**
  A pass and the writer may delete in the same cell at once.
  Both apply one rule to garbage that stays garbage.
  The collector lease goes on fencing passes for what only passes do.

### Listing by prefix

A holder may hand an origin to another: an ephemeral cell migrates to a new incarnation, or is promoted and its reference becomes a fork's.
Each writes the new key before it retires the old, both under `<C>refs/<at>/`.

A listing key by key that runs to several pages can still show neither: the new key is written behind the page already read, the old one retired ahead of the page to come.
So the writer lists `<C>refs/` by delimiter: an origin is then one entry, `<at>/`, which is never empty during a handoff and so never missing.
Passes had the same exposure and list the same way.
[refs.rs](../../crates/bucket_cell/src/refs.rs) is the one place that lists references, and `scripts/rust-rules.py` refuses a flat listing of them elsewhere.

## What stays the collector's

- **Cells with no writer.**
  A deleted cell's removal whole and the references it retires; a base no longer written whose version children hold; what the last child's deletion frees in its parent.
- **What the writer cannot see.**
  A take clears what it finds of its predecessor: the states and segments `states::freeze` lists anyway, and what its recovery read.
  Anything else dead before the take waits for a pass, as does what overflowed the candidates.
- **Everything outside the four kinds.**
  Reaping stale reader pins, trimming read evidence, giving up on forks of dropped versions, recording usage.

## The backstop

Sweeps still run every 6 hours.
Weekly ones would make about a thirtieth of the requests with no new mechanism, but `cladefs-gc --usage` reads what each cell's last pass recorded in its collector lease.
With passes rare, and writers deleting between them, that goes stale.
Whatever bills or enforces quotas by it needs another source before the cadence drops.

If a weekly sweep still costs too much, the next step is a small index in the bucket of the cells that need a pass (a reference retired, a cell deleted), listed instead of every cell.
It is not worth building before that.

## Checking the rules

[`spec_models::bucket`](../../crates/spec_models/src/bucket.rs) (`bazel test //crates/spec_models:bucket_spec_test`) models the writer's delete beside takes, forks and passes.
Each rule has a spec mutation that loses data without it:

- `writer_counts`: it deletes only on a counted state.
  Otherwise a take that froze before the state loses what the state dropped.
- `writer_lists_after`: it lists `<C>refs/` after the state.
  Otherwise a fork that checked in between loses its origin.
- `writer_keeps_recovery`: it keeps what each origin's recovery reads, not only what its extents are in.
  Otherwise an origin keeps its extents and can't be recovered.
- `writer_prefixes`: it lists by delimiter.
  Otherwise an origin handed over between two pages is missed.

The hand mutants are `crates/bucket_cell/mutants/writer-cleanup-*.patch`.

## Alternatives

- [collector-in-flight-declarations](../../dead-ends/collector-in-flight-declarations.md): writers telling the collector what they have in flight.
  Not needed here: the writer decides for itself.
- [reference-tombstones-in-place](../../dead-ends/reference-tombstones-in-place.md): on retiring references, which stays the collector's.
