---
id: doc-28
title: 'Frozen formats: every later build reads every frozen version'
type: specification
created_date: '2026-11-23 12:00'
updated_date: '2026-12-24 12:00'
---
# Frozen formats: every later build reads every frozen version

Design, 2026-11-23 (the user: "as this goes into production, we really need to finalize these
formats ... so that we can no longer make backwards incompatible changes"). It ends AGENTS.md's
"No migrations, ever" (2026-11-05) for every format it freezes, and replaces doc-11's rules 1, 2
and 4 for them. The work is board 10033's subtasks. Decisions taken without the user are hotbed
questions 494–498 (project cladefs).

## The baseline: 2026-12-24

cladefs was still not in production on 2026-12-22, and carried readers of versions no one's data
would ever need. The user had every version before that day's dropped, once (hotbed question 742):
their decoders, conversions, golden cases, the storage sweeper, and the formats only they used (the
text `formats` object, flat keys, the POSIX WAL and its volumes, making records, Fxfs).

Two days later the user moved the baseline once more (hotbed question 744). Storage version 14
(bucket layout 46) has a cell's record name the one local directory that is the cell, and hands a
cell over by one write of it. Reading 13 beside it would have kept the pending hand-overs it
replaces. So 13 is dropped too, and a bucket of it is converted, once and in place, by
`cladefsctl sweep-storage` (`bucket_cell::upgrade`, the one place that reads bucket layout 45), with every
host and collector of it stopped. Its cases of layout 45 are in `crates/bucket_cell/testdata/layout-45`.
The converter goes with the next storage version.

Each family's `oldest` is its version of that day, and the oldest storage version is 14. The machinery
below is whole, and holds from there on: the first change of a format after it is a version read
beside version 14's, written once the bucket is ratcheted. An object of a dropped version is
refused by name, as one of a newer build is.

## What changes

Until now a reader refused every version but its own, and a format changed outright: cells and
buckets of the old format were made again, never read. That was right while nothing held data
anyone kept. In production a bucket holds tenants' only copy of their disks, an ephemeral host
the only copy of its cells, a replica directory acked commits no bucket has yet. None of it can
be made again.

So, once a format is **frozen**:

1. **Every later build reads every version of it from its frozen one on**, `oldest..=current`,
   and refuses any other by name (newer ones too: a rollback past a change is still refused).
2. **A change is a new version, never an edit of an old one.** The old version's decoder, and the
   types it decodes into, stay as they are for good; the new reader converts what it reads into
   the current types (e.g., `From<V46> for V47`). Or the change goes
   through an extension point the format already has (an unknown key kind the collector keeps, a
   protobuf field), which needs no version.
3. **Nothing frozen is rewritten to convert it, new versions wait for the ratchet, and writing has a
   floor (the user, 2026-12-17).** Old versions are read as they are, for as long as they exist.
   A build writes `CURRENT_STORAGE` and `CURRENT_STORAGE - 1`
   (`formats::gates::OLDEST_WRITABLE_STORAGE`), keeping rolling upgrades and one-step rollbacks
   safe while mixed old and new nodes run side by side, and refuses hard to write to any bucket
   ratcheted below `OLDEST_WRITABLE_STORAGE` (naming the bucket's level, the floor, and
   `cladefsctl ratchet`). When adding version `N+1`, the `N` writer stays and the `N-1` writer is
   deleted in the same change. New buckets initialize every family's gate to `current` at format
   time. A bucket at a version this build doesn't read is refused (`GateError::Unread`). One past it
   whose `metadata.json` still names, in `storage_versions`, a version this build doesn't
   read is opened with a warning (the user, 2026-12-22): new cells work, and each old object is
   refused as it is read.
4. **What proves it: a golden corpus.** Each frozen format keeps, in the repo, objects of every
   version it reads, written by the build that froze or changed it, and what each decodes to.
   Those files are append-only (`scripts/format-freeze.py`, in CI and the commit-msg hook): a
   change that stops reading one fails its test, and deleting or editing one fails the push.
5. **New versions are welcome when they are the best design — confirm with the user first.** Do not
   bend designs around an awkward old format to avoid a version bump; propose the new version and
   get direct confirmation from the user.

What isn't frozen keeps the old rule: refused unless it is this build's.

## Which formats are frozen

| Class | Formats | Frozen? |
|---|---|---|
| Only copy, in the bucket | cell heads, collector leases, the bucket's identity and registry, references, retired marks, mirrors, pins, holds, the ephemeral index and tombstones (keys), checkpoints, segment and moves footers, marks, objectid blocks, read evidence; extent frames; KMS objects and wrapped keys of every backend; the key grammar | Yes |
| Only copy, on a host's disk | cell directories (`store`, segment logs, `wal`, local checkpoints, ephemeral keys, hand-over records and ancestry); ephemeral host directories; block devices' roots and nodes | Yes |
| Only copy, inside a cell | block devices | Yes |
| Long-lived files | Firecracker snapshots' extent device state (zygotes outlive builds); machine snapshots' metadata (`machined`) | Yes |
| Wire across builds | the peer service (a rolling upgrade's hosts), the control and mount APIs (a VM manager upgraded apart), the virtio device (a guest restored onto a newer VMM) | Grows only, checked (`buf breaking` in CI, `go/compat.sh`; versioned state) |
| Wire within a build | VM process and daemon (`wire::VERSION`): installed together, and a daemon's restart ends its VMs | No: exact, as now |
| Caches and diagnostics | the part cache, read traces, stats | No: refused and rebuilt |

## One version per family, read by range

A family is the formats one writer writes together: the bucket's objects (`bucket_cell::layout`),
a cell directory's files (`local_cell::layout`), an ephemeral host directory, a block device, extent frames, each KMS backend's. Each family has one version number: every object it
writes says the version it was written in, and a type
that didn't change between two versions decodes the same in both (`46.. => HeadV46`). A bump for
a checkpoint's change doesn't darken a bucket's identity: the identity of 46 is still read.

Each family declares itself once, in the `formats` crate's type:

```rust
pub const FORMAT: formats::Format = formats::Format::new("bucket layout", 46, 46);
```

`oldest` is fixed when the family freezes and never rises; `current` only rises. `Format::check`
is every reader's one version check, its refusal naming the family, the version found and the
range read. `scripts/format-freeze.py` refuses a push that raises `oldest` or lowers `current` of
a frozen family.

## The golden corpus

`formats/<family>/<version>/` at the repo's root, for each version of `oldest..=current`:

- `<case>.bin`: an object as that version's writer wrote it, made once by the build that froze or
  changed the family (`CLADEFS_FORMATS_WRITE=1` on its corpus test writes cases missing, never
  rewrites one);
- `<case>.txt`: what it decodes into, as that version's type (`{:#?}` of `HeadV46`), which
  never changes, as `HeadV46` never does;
- `fingerprint`, for families bincode serializes: `formats::TypeFingerprint` of the version's
  types, so that editing a frozen type, or the current one without a new version, fails, where no
  case exercises what changed (an enum's variant). A JSON family's cases cover each variant
  instead, as JSON names what it holds.

Each family's corpus test (`formats::golden::check`) asserts that every version of
`oldest..=current` has a case, that each case decodes, by its version's decoder, into its
`.txt`, and that the family's current reader reads it; and that the current version's cases are
exactly what this build's writers write, byte for byte, so that a writer changing what it writes
is a new version. A conversion (`From<V46> for V47`) has a test of its own over the old version's
cases (`formats::golden::cases`): the corpus proves an old version is read, not what it is read
as. The script refuses a push that changes or
deletes any file under `formats/`, or a frozen family's `oldest`; the only way past it is a
`Breaks-format:` line in the commit's message naming the hotbed question in which the user
agreed to that break.

## What lets a format grow

A frozen format can grow only through what it can say, so each family was made able to before it
was frozen, and a new one is designed so:

- **Every object says its version**, before anything that depends on it is decoded: a head, a
  checkpoint, a segment's footer, a journal's record, a snapshot's device state.
- **Versions are numbers**, never one digit of a magic, and are covered by the object's MAC where it
  has one.
- **A field added is a new version**, but where a format's readers keep the fields they don't know and
  write them back: bucket metadata and WAL loss declarations, both JSON
  (AGENTS.md). Reading past a field isn't enough: bucket events are protobuf, but an older build
  that publishes drops what it doesn't know.
- **The peer service says each family's versions**, the range read and the one written, so that a
  member reads a writer's logs whenever it reads their versions.
- **Numbers in keys and file names are base 32.**

A family freezes when its corpus lands, with `oldest` its version then.

## Version ratchets (partial upgrades and rollbacks)

Reading `oldest..=current` alone makes an upgrade forward-compatible once every node runs the new
build, but it does not protect a **partial/rolling upgrade** or a **rollback**: as soon as the first
upgraded node writes version `V+1`, any node still on version `V` (or rolled back to `V`) refuses
it.

Golden-corpus pinning (`formats/<family>/` + `Format::check`) stays per format, while upgrades wait
on one number for them all, the **storage version** (`formats::gates`), which rises by one with any
change of a stored format. Each bucket keeps its own in `metadata.json` (`bucket_cell::metadata`,
itself a frozen family, `bucket metadata`):

- **`storage`**: the version its hosts write. A build reads `OLDEST_STORAGE..=CURRENT_STORAGE` and
  writes `CURRENT_STORAGE` and the one before it (`OLDEST_WRITABLE_STORAGE`), if it reads that.
- **`storage_versions`**: every version the bucket's `storage` has been at, recorded by the same
  write that raises it, so the bucket never holds objects of a version the list lacks.
- Its readers keep fields they don't know and write them back.

How it is used:

- **At format time**, `cladefsctl format-bucket`, or the first host of an empty bucket, writes it
  with this build's `CURRENT_STORAGE`.
- **At boot**, `cladefsd` settles its home bucket's by `[bucket] ratchet`. `"manual"`, the default,
  leaves it where it is, and refuses to boot below the write floor (`BelowWriteFloor`). `"latest"`
  raises the bucket to the build's current. Either refuses a bucket past the build's current
  (`AheadOfBuild`). Versions in `storage_versions` the build doesn't read are only warned of.
- **While running**, each host rereads the metadata of every bucket it has open, by `If-None-Match`,
  so that a ratchet takes effect with no restart.
- **Writers** ask the bucket's `formats::Ratchet` which version to write, only where a format
  differs between `CURRENT_STORAGE - 1` and `CURRENT_STORAGE`, and refuse a feature only the newer
  has (`ENOTSUP`) until the bucket is there. `Bucket::ratchet()` has no default, so that a wrapper
  can't forget it. Before a write, a version below the floor is read again from the bucket, then
  refused.
- **Peers** say the range of each family they read and the version they write, so that hosts of two
  builds work together on a bucket not yet ratcheted.
- **`cladefsctl ratchet URL`** (or `--storage N`) raises a bucket by a conditional write: never
  lowered, never past what the build writes. `cladefsctl formats URL` prints where a bucket is, and
  works on one this build doesn't write.

To add storage version `N`: raise `CURRENT_STORAGE` and the changed family's `current`, keep the
writer of `N - 1`, choose between the two by the ratchet, delete the writer of `N - 2`, and add the
new version's golden cases. The readers of every version from `OLDEST_STORAGE` stay.

## Upgrading, once frozen

A host's upgrade is still its drain (`docs/operating.md`), and with ratchets a rolling upgrade
across a format version bump is two-phase:

1. Roll out the new build across all hosts (daemons, `cladefs-gc`, VMMs). Because each build writes
   `CURRENT_STORAGE - 1` and `CURRENT_STORAGE`, the bucket must already be ratcheted to at least
   `CURRENT_STORAGE - 1` before upgrading. While mixed builds run or during bake, writers stay at
   `CURRENT_STORAGE - 1` so old and new hosts interoperate and any host can roll back cleanly.
2. Once the fleet is upgraded and rollback is no longer needed, run `cladefsctl ratchet` to ungate
   `CURRENT_STORAGE`. After ratcheting, older builds refuse the bucket on boot.

That needs `[bucket] ratchet = "manual"`, the default, on every host. Under `"latest"` the first host
upgraded raises the home bucket, and hosts of the older build then read nothing written at the new
version: right where every host is upgraded at once.

To upgrade a bucket across more than one storage version, either step through the last build that
writes each version in turn, or run `cladefsctl ratchet` first (or boot with `[bucket] ratchet =
"latest"`) once no older hosts remain on the bucket.

## Undoing it

Unfreezing a family is deleting its corpus and its range with a `Breaks-format:` line; the
user's decision alone.
