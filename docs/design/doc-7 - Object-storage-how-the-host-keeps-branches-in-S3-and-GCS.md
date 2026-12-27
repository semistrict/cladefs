---
id: doc-7
title: 'Object storage: how the host keeps cells in S3 and GCS'
type: specification
created_date: '2026-10-17 01:31'
updated_date: '2026-12-24 12:00'
---
# Object storage: how the host keeps cells in S3 and GCS

This is the bucket protocol: what a cell is in a bucket, who may write it, when a commit is safe there, how a cell is forked and read, and what may be deleted.
`crates/bucket_cell` is the protocol, `crates/local_cell` the host's side of it (the cell directory and the uploader), `crates/extent_frame` the objects' format.
Words are the [glossary](../glossary.md)'s.

It must give:

- **A commit is safe once uploaded**, and a host says which commits are.
- **One writer a cell**, which any host may replace, with no service but the bucket: no lock server, no database, no heartbeat.
- **Forks in O(1)**, on any number of hosts at once, sharing the parent's extents.
- **Caches that may be lost.**
  The bucket holds the cell; a host holds what the bucket does not have yet (the write-ahead log) and copies of what it does (the part cache).
- **Space back**, without ever deleting what a live cell, a version or a fork can still read.

Related designs, not repeated here: [the peer WAL](peer-wal.md), [version readers](version-readers.md), [writers' inline cleanup](writer-inline-cleanup.md), [encryption](<doc-16 - Per-tenant-encryption-at-rest-tenant-KEKs-cell-KEKs-vdisk-DEKs.md>) and [frozen formats](<doc-28 - Frozen-formats-every-later-build-reads-every-frozen-version.md>).

## Decisions

Settled with the user on 2026-10-16, unless dated otherwise.
Code cites them by number.

1. **One format, locally and in the bucket.**
   A closed segment is byte for byte the object uploaded, so an upload is a PUT of the file.
   One restamped by a rebase (Uploads, Recovery on the same host) is restamped in memory as it uploads.
2. **The client is the `object_store` crate** for S3 and Azure Blob Storage.
   GCS is reached over gRPC by a client of cladefs's own (`bucket_cell::gcs`), zonal buckets too (2026-12-06); `object_store` finds its credentials alone.
3. **When the lag reaches its bound, commits stall.**
   They wait, and do not fail; reads go on.
   A host that cannot reach object storage stops its guests' commits rather than lose more than the bound, as a hard NFS mount hangs.
   What the bound is: Uploads, The lag bound.
4. **Takeover is explicit.**
   No head expires and no host sends heartbeats.
   Whatever moves a VM takes its cells' heads.
   The displaced writer learns of it at its next acknowledgement, and answers `EROFS` from then on.
   It loses at most what it had not acknowledged.
   A take carries its placement's **fencing token**, and one with a lower token than the head's is refused (`ESTALE`), so that a host cut off never takes a cell back from the placement after it.
5. *Replaced by 6.*
6. **Forks are made from versions only** (2026-11-18).
   There are no live forks of a head: a version is immutable, so any number of hosts fork it at once, none of them its writer.
7. **Compression is zstd, level 1**, each 1 MiB part on its own.
   A part need not land straight in a guest's DAX pages: the window maps the extent daemon's memory, never a file.
   Measured 2026-10-19 (c3-standard-8, a guest's pgbench over DAX, its cell in GCS): against raw parts, level 1 cut what pgbench uploaded from 1.9 GiB to 124 MiB and ran 14% more transactions a second; a file system benchmark's sequential writes were 6% slower.
   Level 3 compressed that benchmark's data no further and wrote 6% slower again.
   `[bucket].zstd_level` sets another; 0 stores parts raw.
8. **Garbage collection is its own process**, `cladefs-gc`, which any host can run, any number at once.
   Writers also delete their own cells' dead data as they go (2026-12-17); the collector is the backstop, and alone does the rest.
9. **Tests run against real servers**: RustFS for S3 (`scripts/test-rustfs.sh`), Azurite for Blob Storage (`scripts/test-azurite.sh`), and a directory of the host's (`file:///DIR`).
   Every bucket runs one conformance suite (`bucket::conformance`).
10. **Lineage is the bucket's alone.**
    A host keeps no record of which cell was forked from which.

## Layout

Every object of a cell is under its prefix, `<C>` below: `tenants/<tenant>/cells/<cell>/`.
Numbers in keys are 13 digits of Crockford's base 32 in lower case, whose ASCII order is their values', so that listings sort.
Operators type `TENANT/CELL` with no leading zeros.
No key is longer than 1,024 bytes, the most the clouds take.

| Key | What | Written |
|---|---|---|
| `<C>head` | the taking record (The head) | created, then updated conditionally |
| `<C>e/<E>/seg/<segment>` | a segment by epoch `E`'s writer; segments count from 0 without gaps | once |
| `<C>e/<E>/ext/<segment>/<sequence>` | an own extent, which that segment names | once, before the segment |
| `<C>e/<E>/ckpt/<segment>` | a checkpoint, the cell's state as of that segment | once |
| `<C>e/<E>/state/<n>` | a state of epoch `E`: what its writer acknowledged | once |
| `<C>refs/<at>/<tenant>.<cell>` | the reference of a fork made at the end of segment `at` | once; deleted by the child's cell's pass |
| `<C>refs/<at>/reader-pins/<run>` | a reader pin ([version readers](version-readers.md)) | rewritten until its reader closes |
| `<C>retired/<at>/<tenant>.<cell>` | the mark of a reference retired | once, kept for good |
| `<C>reads/<at>/<tenant>/<id>` | read evidence of a version (Reading) | rewritten as it grows |
| `<C>gc/lease` | the cell's collector lease, and what its last pass recorded | created, then updated conditionally |
| `objectid/<block>` | a block of object IDs taken (Object IDs) | once, kept for good |
| `identity` | the bucket's format, number and random ID | once, by its formatting |
| `buckets` | the record of every bucket | updated conditionally |
| `events` | control-plane events that daemons poll and the collector reads | updated conditionally |
| `metadata.json` | the storage version hosts write, and every one the bucket may hold | updated conditionally |
| `tenants/<tenant>/kek` | the tenant's KEK under the bucket KMS (doc-16) | created, then updated conditionally |
| `ephemeral/<bucket>/<incarnation>.decommissioned` | the tombstone of a host gone for good | once |
| `lost-wal-volumes/<uuid>` | a WAL loss declaration ([peer WAL](peer-wal.md)) | once |
| `probe/<nonce>` | a startup probe's own object (The head) | deleted by the probe; one left behind, by `cladefs-gc` after an hour |

The keys of cross-bucket mirrors (`<C>mirrors/`, `mirror-pins/` and `mirror-holds/` under `<C>refs/<at>/`) are of the format and are kept wherever they are found, but nothing writes them.

**Keys written once.**
A cell's segments, own extents, checkpoints and states are created once, and never again at the same key, not even after a deletion.
So a key names one object for as long as anyone reads it, and readers and caches go by the key alone (invariant `KeysWrittenOnce`).
The writer's epoch in the key is what makes this true with two writers: a displaced writer's segment 7 and its successor's land at two keys (rule `epoch_keys`; without it they overwrite each other).

**Epoch paths.**
The epoch is a path component, so that every listing the protocol makes is of a prefix ending in `/`, with no order relied on and no start key: directory buckets (S3 Express One Zone, GCS Rapid) give no more than that.
Results are sorted here, never by the bucket.

**Unknown keys are kept.**
Every key is classified in one place (`layout::Role`).
One this build does not know is never deleted, and under `<C>refs/` it counts as a keeper: it may be a newer build's.

**Formats.**
The taking record says first the format of the cell's objects, so that a reader refuses a cell of a format it does not read, by name, before it reads or writes anything else of it.
Which versions a build reads and writes is doc-28's.

**Object versioning.**
Nothing here needs it.
A cell is shredded by taking its wrapped keys out of `<C>head`, and a tenant, under the bucket KMS, by replacing its KEK object, which holds only while no older version of the object is kept.
So a bucket with versioning on needs a lifecycle rule that expires non-current versions, or versioning off (doc-16, Shredding).

### Object IDs

A cell's ID is an object ID, `bucket << 48 | block << 24 | n`, given once and never again, in any bucket.
An extent's ID names its cell by that ID alone, as forks share their parents' extents by it, and a host's caches key by it: two cells of one ID would read each other's pages.

An allocator takes a block of 2^24 IDs by creating `objectid/<bucket << 24 | block>`, which only one taking does, and gives the IDs out in order, with no request but the block's first.
Blocks are chosen at random, so that allocators at once seldom meet, and are kept for good.
A block's unused IDs are lost with its allocator.
Bucket number 0 is for IDs that tests name, and 65535 is unused, so that no ID is `u64::MAX`.

Nothing outside names a new cell's ID: a request to make a cell or a fork is told the ID it got.

## Segments

A segment holds the extents sealed by one or more commits, and a footer saying what each commit did.
Every object that holds data (segments, own extents, checkpoints) is framed alike:

- **The data**, in parts of 1 MiB, each compressed on its own, or raw where that is no smaller, at offsets that are multiples of 4 KiB, so that a host reads them bypassing its page cache.
- **The footer.**
  For a segment: its cell, number and epoch; its commits; each extent sealed in it, and the own extents committed with it; the extents freed, the cell's own and inherited; the root; the next sequence number; the versions cut at its end.
- **A table of the parts** (33 bytes each: where, how long, a CRC32C, the encoding, a tag) **and a trailer.**
  One ranged GET of the object's end finds them; a second is needed if they are long.

Consequences worth knowing:

- An upload needs no separate index: a cell's state can be rebuilt from its footers.
  A commit that holds no data (frees alone) is a segment of a footer alone.
- CRCs are over stored bytes, by part, because a part is what a host fetches, and so that it checks what a peer or a file gave it before it opens it.
  They need no entry an extent in a checkpoint.
- Data is encrypted.
  Footers and checkpoints are authenticated but not encrypted, so that the collector reads them and holds no key.
  An object neither encrypted nor authenticated is corrupt.
- A footer names no segment before it: the head says which segments are the cell's.
  A footer names data in its own segment and own extents, never in another segment.

An extent of 4 MiB or more is an **own extent**, an object by itself, uploaded before the segment that names it.
Its key names that segment, which is how the collector knows what may yet name it.
(An object declaring what a writer has in flight was rejected: `dead-ends/collector-in-flight-declarations.md`.)

### On the host

A guest's writes go raw into the cell's open segment, and each commit's record into that segment's log.
The segment closes when it is full (32 MiB), when it is 60 s old, at the upload interval, when a commit waits for its upload, when a version is cut, or as the uploader stops.
Closing it is framing it.
The raw file and its log go only once the framed file is safe and its commits are local.
A crash before that leaves both, and opening the cell closes the segment again from its log.
Nothing the bucket has not acknowledged leaves the host.

**Framed in place.**
Where compressing would save less than an eighth, the raw file becomes the framed file, with a footer, table and trailer appended: the data is written once.
Otherwise a compressed copy is written.
A sandbox host's daemon wrote some 2.3 times what its guests did when every segment was copied.

**A commit may span segments** (the user, 2026-10-23, over footers naming data in other objects).
A guest that writes more than a segment before it commits fills segments that hold no whole commit.
Copying their extents out into the commit's segment would write everything twice.
Instead each such segment's footer says which runs of its data the unfinished commit goes on with (`continued`), and the segment in which the commit ends completes it.
Three rules keep the commit whole:

- a reader holds those runs aside and applies them only with the segment that ends the commit;
- a writer acknowledges only segments that end a commit, so that no acknowledged state and no checkpoint holds half of one;
- a take cuts back to the last segment that ends a commit.

A segment the guest is still filling between commits is left open for its next commit, for 30 s at most, unless something waits for its upload.

Closed segments waiting for the uploader may be joined, so that small commits do not cost a PUT each: never across a version's cut, never splitting a commit.
A segment whose dead runs were punched out locally goes only together with the commit that freed them; alone, it would upload holes a reader of the earlier commit needs (rule `wal_coalesce_covers_punched`).

## Checkpoints

A checkpoint is a cell's state as of a segment, so that opening a cell does not read every footer it ever wrote.
It is a table sorted by extent ID, in 64 KiB blocks with a CRC each, with a block index, so that a host looks one extent up with a read of the object's end and one block.
After the table come the rest of the state and the lengths of the cell's segments, which the choice of what to relocate reads.

A writer writes one every 64 acknowledged segments, beside its uploads; failing to costs nothing but a longer recovery.
On a clean close it writes one if 8 segments or more are past the last, or one of them freed extents or cut a version, or the cell has none.
A checkpoint is created first, then named by the writer's next state.
One never named is no reader's.

**Recovery** reads the checkpoint the head names, then the footers of the segments after it, by their keys, 32 at once: no listing.
A fork with no checkpoint of its own starts from its parent's checkpoint at its origin.
That one is written as the fork is made (Forks), by a key the child can work out, so that nothing lists another cell to recover this one.

A reader that finds gone what its head named reads the head again.
Changed, a newer checkpoint may cover what went, and it starts again.
Unchanged, the cell is lost.
This is exact, because a segment is deleted only once a checkpoint the head names covers it.
So too, a fork that had no checkpoint, and finds its parent's state gone, looks whether it has one since.

## The head

A cell's head is two things, which a reader joins (`layout::Head`):

- **The taking record**, `<C>head`: what made the cell, its wrapped keys, the epoch and holder of its writer's taking, the fencing token, the local directory that is the cell, how many times the record was written, and the WAL's backup peer.
  Every update is conditional on the version last read (`If-Match`, or a GCS generation).
  It changes on a take, a placement raising its token, a deletion, a shredding, a key rotation, a hand-over, or a change of backup peer, and never for a commit.
- **The states** of each epoch, `<C>e/<E>/state/<n>`: where the cell ends, which epochs wrote which segments, the checkpoint, the versions, and the versions dropped.
  Each is written once, by its epoch's writer, one at a time, each built on the last.

The record is not rewritten for each commit because an object store takes few writes to one key (GCS about one a second).
States are new keys, and most commits write none.
One is written when there is something to name (a checkpoint, a version cut, dropped or shared), and after 256 segments with nothing to name, so that a take has few footers to walk.

A record's bytes are never the same twice.
Each write counts itself (`swaps`), because S3's ETag may be a hash of the content: a record that went from A to B and back to A would satisfy a condition on the first A.

**Acknowledging.**
Once a segment has landed, and every one before it, the writer sends one GET of the taking record.
If it finds the writer's own epoch and holder, not deleted, shredded or handed over, those segments are the cell's, and their commits are uploaded.
Otherwise the writer is fenced, and stops for good.

- *Why a GET is enough:* a taker claims the record first and lists the segments after.
  If the GET found the old taking, the segments it counts landed before the claim, so the taker's listing holds them.
  Without the check, a displaced writer tells its guest that commits are safe which the taker never saw (rule `head_swap`).
- *The segments are fixed before the GET is sent.*
  One that lands after it may have landed after a take, which froze the cell without it (rule `prefix_before_get`).
- *A version comes with its segment.*
  The segment that cuts it lands, then the state that names it, then one GET counts both.
  A state that named it sooner would name a version at a segment the cell may never hold (rule `versions_acked`).

**Taking a cell**, to open it the first time, after a crash, or on another host:

1. Claim the record, conditionally, at the next epoch.
   Refused if the cell is deleted, shredded, still being forked, or ephemeral, or if the head's token is higher.
2. Freeze where the epoch before ends: its newest state, then a listing of its segments, walked from that state's end to the first one missing (rule `contiguous_prefix`: counting past a gap would name a segment that never landed), and back to the last that ends a commit.
3. Recover, and write the first state of the new epoch, carrying the versions over (rule `versions_carried`).
   A version dropped whose cutting segment is past the old state's end stays dropped, because the old state says so (`dropped`, rule `dropped_named`); its footer alone would bring it back.
4. GET the record.
   Only once it still names this taking does the writer acknowledge anything.

What a displaced writer uploads after the claim is never counted and is garbage.
A take keeps the backup peer the record names until that peer's commits are uploaded ([peer WAL](peer-wal.md); rule `wal_preserve_on_take`).

**Hand-over.**
A live migration moves a cell from one host to another with one conditional write of the record, made by the target once it has the cell whole on its own disk (`bucket_cell::head::handover`, model `handover`).
The record names the one local directory that is the cell (`copy`), and counts its own writes (`swaps`).
The source closes the cell and offers it: the directory, and the count, which it writes nowhere in the bucket.
Any write of the record since ends the offer: a take, a deletion, or the source's own before it opens the cell again.
So nothing is reserved, and nothing is left to finish after a crash of either host: the record alone says whose the cell is.
Cells of both kinds move so, each by a hand-over of its own; a VM's all at the same time.
Moving several by one decision was given up (`dead-ends/several-cells-by-one-hand-over.md`).

**Minting.**
A writer mints extent IDs from its epoch's own range (the epoch in the bits from 40 up).
Two writers of a cell never give one ID to two extents, not even a writer that is displaced and does not know it yet.
Host caches keyed by extent ID rely on this (rule `epoch_sequences`).

**Trusted reads.**
Anyone else who acts on a head (a fork, a pass, a version reader) reads the record, then lists the states and reads the newest, then reads the record again.
It acts only if the record did not change, and names the epoch of the newest state.
Each part has its failure:

- mid-take, the newest state may be a late one of the writer displaced, naming a version shared or dropped that the taker does not carry (rule `states_trusted`);
- a take that lands between the two reads hides in the same way (rules `collector_reread`, `reread_after_listing`);
- segments past the newest state's end do not count, even if they landed: one may free an extent that the state still reads (rule `collector_to_state_end`).

A reader that finds a take mid-way waits a little and tries again, then gives up (`Raced`).

**Ambiguous writes.**
A create or update that failed may have landed.
It is resolved by reading the object back: every write's bytes are unique to its writer, so finding them means it landed.

**The probe.**
At a host's first attach to a bucket, and as `cladefs-gc` starts, a probe checks that the bucket refuses a create where an object is, and an update on a stale condition, and that its clock can be relied on (Garbage collection, Time).
The host refuses a bucket that fails.

## Uploads

Each commit goes through:

1. **Ordered:** the commit completes, in order, in the cell's memory and log.
2. **Wal**, where asked for: a backup peer has it too ([peer WAL](peer-wal.md)).
3. **Local:** the host's disk has it, across a loss of power.
4. **Uploaded:** its segment is closed, framed and in the bucket, its own extents before it.
5. **Acknowledged:** the GET of the head after that found the writer's taking still.
   Whoever waits for the commit's upload is answered, the write-ahead log lets go of the segment, and its file moves into the host's part cache.

Three invariants: what is uploaded is local already; the acknowledged segments are a prefix of the cell's, with no gap; an object is uploaded before anything that names it.

At most 32 segments of a cell upload at once, and the host makes at most 64 requests at once.
A local commit waits for the upload interval at most (1 s) before its segment closes.
When nobody waits for an acknowledgement, those of 1.5 s are made with one GET.

**The lag bound.**
What waits to be uploaded is on the host's disk, so the disk is the bound.
A cell's commits stall while its disk is under pressure, the cell's tenant is past its fair share of it, and the cell has segments waiting.
A tenant within its share commits on, so that one tenant's backlog does not stop its neighbours.
No count of commits or bytes bounds the lag besides.

**Failures.**
A request that fails is retried for as long as it fails, 50 ms apart at first, then up to 5 s: the backend may be out of reach for hours, and commits wait.
What no retry can change is not retried: credentials refused, a request the bucket calls malformed, a storage version this build does not write.
Each kind's failures are logged with the bucket's own error as they start, every 30 s and as they end, so that a bucket failing for good says why commits wait.

**Recovery on the same host.**
Opening a cell takes its head, recovers it from the bucket, and puts the write-ahead log after its end, by commits:

- the cell's last commit is one of the log's: the segments up to it had landed, and the rest go on after it;
- it is the commit the log starts from: all of the log goes on after it;
- it is neither: another writer's commits moved the cell on.
  The cell refuses to open (`ESTALE`) until `cladefsctl take` drops the log, and the commits in it, which were never acknowledged, are lost (rule `wal_follows`).

The segments that go on are stamped with the new epoch and new numbers in memory as they upload; their files stay as they were.
Opening on another host is the same with no log.

**Relocation.**
Compaction is a writer's, never the collector's.
At a checkpoint the writer picks its own segments that are less than half live, and its small ones once it has many, but none that a version or a fork reads.
It reads their extents into the host's cache, and lists them as unwanted.
The block device over the cell takes some of them at each flush that writes its tree, 1 MiB at most, as only it knows which of their blocks are live.
It writes those again and frees the extents, just as it does those it finds sparse itself.
The segments they were in are then dead, as any whose extents are freed.
The cell copies nothing: an extent is freed, or stays where it was written.
A round picks no more than the cell uploaded of its own, 128 MiB at most, and nothing while the disk is under pressure: it doubles a cell's uploads at worst, but for the tree's nodes.
It takes small segments only once its budget covers them all, or 8 MiB of them: a few cost more in nodes than they hold, and would use up what the others need.
Extents inherited from a parent are not relocated.
What an idle cell's last round picked stays until its next flush.

Builds before 2026-12-28 had the cell copy whole extents, by a commit that moved them.
Such commits are still read, and a reader whose object is gone still looks its extent up again, as such a build may be the cell's writer.

### Memory

A bucket slower than its guests costs a host disk, not memory.
The uploader reads a segment only once the host's **upload memory** has room for it, and holds it once however often it is retried.
That budget is `[bucket].upload_memory`, or a 32nd of the host's memory, between 512 MiB and 4 GiB.

The extent daemon sums every part of what it may hold (`cladefsd::process`): uploads, framings, fetches, the cell page cache, the cells' maps of their extents, and the rest.
It counts each sample of its anonymous memory past that sum.
One is memory that no part holds, which is a bug or the allocator, and what an operator alerts on (`cladefsd_process_anon_over_budget_total`).

What is freed goes back to the host: allocations of 1 MiB or more are mapped alone and unmapped as they are freed.
By default glibc keeps freed buffers in an arena a thread.
With a bucket slowed to 300 ms a request and a 512 MiB upload memory, the daemon reached 5.9 GB, 2.6 GB of it in arenas, and the host's OOM killer took it.
Mapped alone, and with one copy of each upload, it stayed under 720 MB.

## Forks

A fork is a new cell whose state starts as a version's of another cell, its **origin**.
Its extents keep their IDs and stay in the parent's objects, which the parent's cell keeps while a **reference** under its prefix names the fork.
A free by the child drops only the child's claim, and one by the parent only the parent's.

Any number of hosts fork one version at once.
Nothing of the parent's is written but a reference each:

1. If the child is another tenant's, check first that the version is named and shared, before the child is given keys to it.
2. **Create the child's record**, saying it is being forked (`Forking`), with its keys.
   If another cell has the ID, the fork fails.
3. **Write the reference** under the parent's cell, `<C>refs/<at>/`.
4. **Read the parent's head** (a trusted read).
   It must still name the version, at that segment and epoch, shared if need be.
   If not, the fork fails.
5. Make sure that the parent has a checkpoint at the origin, which the child recovers from.
6. **Update the child's record**, conditionally: made (`Clone`).
   Only now is there a fork.

Why this order:

- *The record before the reference* (rule `clones_record_first`).
  A host may die between them.
  A reference that no record names would never be retired, and would keep the parent's state for good.
- *The reference before the version is checked* (rules `clones_refer_first`, `forks_check_versions`).
  A pass over the parent reads its head, then lists the references.
  If the fork finds the version still named, its reference was written before the drop, so a pass that reads the version dropped lists the reference after.
  If it finds the version gone, it fails.
- *Being made, then made* (rules `forks_pending`, `collector_abandons`).
  A fork whose host died holds nothing and stops no pass.
  When its version goes, the collector gives up on it, by the same conditional update that would have made it, so that one of the two wins.
  A fork found being made by its own child's next opening goes on from step 3.

Forks of the default tenant's versions (base images) need no sharing.

**Ephemeral cells** live on one host's disk.
A fork that is one still has a record in the bucket, saying which host's incarnation holds it, and a reference that keeps its origin.
When the host is **decommissioned**, its incarnation's tombstone lets the collector give up on them.
A fork writes its record and then looks for the tombstone; a decommissioning writes the tombstone and then looks for records.
So one always sees the other.

**Deleting a cell** is one conditional update of its record to the final epoch, which no writer takes.
The writer it has is fenced at its next acknowledgement.

- **Forks keep what they inherited.**
  Their references stand, and hold the parent's objects.
- A placement with a lower token than the record's cannot delete the cell (rule `delete_tokens`).
- Deleting a cell that has no record creates one, deleted.
  A create that comes late finds it there and fails.
- A fork that failed deletes only a record that is its own (it carries the fork's random owner number), never one of another cell given the same ID.

**Deleted records stay** where someone slow may still act on their absence: that of a cell deleted before it was made, and of a fork given up on before it was made, whose host may yet write its reference.
Those of cells that were made go with the cell (Dead cells removed whole).

## Versions

A version is a name for a state: the segment at whose end it was cut, and that segment's epoch, with a random ID.
It has no objects of its own.
The state names it, and as long as it does, the collector keeps that state whole.
Any number of hosts open a version read-only; it has no writer and cannot go stale.

- **Only the cell's writer makes versions.**
  A commit cuts one, which closes its segment.
  The footer names it, so that a version whose segment landed survives its writer.
  It is uploaded, and can be forked elsewhere, once a counted state names it.
- **A crash or a take loses no version acknowledged.**
  A taker carries them over.
  A rebase renumbers segments, but never changes a version's ID, by which its holder knows it.
- **Dropping one** is a new counted state without it.
  So a host that is not the writer takes the cell first.
  What the version alone held is garbage once no reference and no reader pin is left at its segment.
- A commit may ask to keep only the last few versions, the older ones being dropped with it.
  A cell names at most 256.
- **Deleting the cell drops them all.**
  Forks of them keep their origin's state, by their references, and open readers theirs, by their pins.

Reading a version whose name may go meanwhile takes a reader pin: [version readers](version-readers.md).

### Shared versions

A version is forked by its own tenant only, unless it is **shared**, which its writer says in a counted state, and can take back.
A fork into another tenant's cell checks that twice: before the child is given keys, and after its reference is written.
Both are trusted reads, because a displaced writer's late state may share a version that the cell's history never shared.
Taking the share back stops new forks; those made keep what they have.

## Reading

An extent is read from the open segment or the write-ahead log if it is there, or else from the bucket, through the host's one fetcher:

- **By whole parts**, keyed by object and part.
  Reads that miss on one part share one GET.
  Each part is checked against its CRC, and opened under the cell's key.
  One that fails is corrupt, and the read fails (`EIO`): a key names one object for good, so there is no newer one to fetch.
- **Bounded:** 64 GETs and 64 MiB at once a host.
  What a guest waits for goes before read-ahead, which leaves it room.
- **Read-ahead** follows each object's reads.
  A window doubles along sequential reads, from 1 part to at most 16 parts.
  Parts next to each other are fetched with one GET.

**The part cache** (the NVMe cache) is the host's, shared by its cells: sparse copies of objects, at their keys, holding their tails and the parts kept.
It is filled by fetches, and by segments moved in as the bucket acknowledges them.
It is emptied by punching holes, the parts least recently read first, within its own limit and what the disk governor leaves it.

- It keeps parts as stored, encrypted, so that a disk gives away no more than the bucket does.
- It has no index file.
  Opening it reads its files' tails, so that a restart loses nothing.
- It never holds anything the bucket lacks, so it can be deleted at any time.

**Peers.**
Hosts of one region and site that share a bucket fetch parts from each other, so that a base image that boots on a thousand cold hosts is not read from the bucket a thousand times.
Each part has one owner, by rendezvous hashing of the hosts' addresses with the object's key and the part.
A host asks the owner, then the bucket.
The owner fetches the part once however many ask, and never asks another peer, so that hosts that disagree on who owns a part never ask in a ring.
An object's tail always comes from the bucket: it is what checks the part.
A peer that fails, is slow, or gives a bad part is not asked for 30 s.
Peers authenticate each other by mTLS, unless it is turned off by name.

**Read evidence.**
Forks of a version record what they read of it in their first seconds, beside the version and by tenant, and later forks fetch that first.
It is advice: nothing relies on it, it keeps no object, and the newest few of a tenant's are kept, for a week at most.

## Garbage collection

The unit of collection is the **cell**, and it is **conservative**, wasting some space for a time (the user, 2026-11-13).
A tenant of a million cells is collected as independently as a million tenants are.
What a pass over a cell decides by is under the cell's prefix, but for a few reads (A pass over a cell, Outside the cell).

The collector copies nothing and holds no key.
Besides it, only writers delete, and only their own cell's data objects, by the same decision function (`collector::CellDataKeep`), from candidates they know rather than list: [writers' inline cleanup](writer-inline-cleanup.md).
The rest is the collector's: dead cells, references, stale pins, read evidence, and what a displaced writer left that its successor did not clear.

### References

A reference is written under the **parent's** cell, the one that holds what the child inherits.
While it stands, passes over the parent's cell keep the parent's whole state at the origin: the objects its extents are in, and what recovering it reads, as a child with no checkpoint recovers through it (rule `origins_kept`).
What the child freed of it since is ignored.
That is the conservative part: the exact answer would take a protocol across cells at every pass.

- **Retired by the child's cell's pass**, once that cell is deleted and has no reference of its own (rule `references_held`).
  A grandchild inherits through the child; retired sooner, the parent's objects would go from under it.
- **This is the one delete that a pass makes outside its cell** (decided 2026-11-13).
  It works the key out from the child's record, and never lists for it.
  Whether a reference may go is a fact of the child's cell, and deleting it changes the parent's listing, which is what wakes the parent's next pass.
  The alternatives, a tombstone in the child's cell or a read of each child's record, cost the parent's pass a GET a reference, a million for a base forked a million times, and leave its listing unchanged.
- **Marked first**, under `<C>retired/`, unless the fork was made (rule `retirements_marked`).
  The host of a fork given up on may still be about to write its reference, which nothing would then retire.
  The parent's next pass deletes a reference that it lists beside its mark.
  A fork that was made wrote its reference before, so its retirement needs no mark, and a base holds nothing of the forks gone.
  (A mark at the reference's own key would keep the origin alive for good: `dead-ends/reference-tombstones-in-place.md`.)

**Chains of forks.**
Every ancestor's state at its fork stays while any descendant lives.
A base and its forks cost nothing of note.
A long lineage in which each generation replaces the last (fork the VM, delete the old one, again) holds every generation's state at its fork, up to a disk's worth of overwritten data for each.
Bounding that would take a child copying what it still inherits into objects of its own, which nothing does.

### A pass over a cell

1. **Looks.**
   It reads the collector lease and lists `<C>`.
   If nothing changed since the last pass, it ends here (Passes that skip).
2. **Takes the lease**, at a new epoch, which fences the pass before it.
   The listing gives the candidates.
   What is written after it is no candidate.
   It comes before the states are read (rule `candidates_first`): listed after them, an object of a newer state would be a candidate that no state read names.
3. **Reads the cell's head**, trusted.
   If the head changes as it is read, or a take is mid-way, the pass deletes nothing.
4. **Gives up** on a fork still being made whose version is gone, and on an ephemeral cell whose host was decommissioned.
5. **Recovers what is kept, then lists the references, and keeps each origin.**
   It recovers the cell's state and that of each version its head names, then lists `<C>refs/`, after the states (rule `references_relisted`), and recovers the cell's state at each origin there, once however many forks name it.
   It keeps the objects that all these states' extents are in, and those that recovering them read.
6. **Checks stale reader pins** again, by listing them, before it deletes them.
   Their origin is kept for this pass all the same.
7. **Checks the lease** is still its own, then deletes what is dead, retires the cell's own reference if it is dead, and deletes references listed beside their marks.
8. **Removes the cell whole**, if it can (Dead cells removed whole), or records the listing for the next pass.

What goes, of the candidates: a segment or own extent that no kept state's extents are in and no kept recovery read; a checkpoint no kept recovery read; a state older than the newest trusted one.
But never one **ahead** of the head: of its epoch or a later one, at or past its end, which its writer may be about to name (rule `collector_epochs`).
An object of an earlier epoch is never ahead, as its writer can acknowledge nothing more.
It does not go by the cell's next sequence number, because extents are not committed in the order of their numbers.

**Listing the references by delimiter.**
The pass lists the origins' prefixes, `<C>refs/<at>/`, not the references.
A real listing is read a page at a time.
When one keeper of an origin replaces another, the new key is written before the old one goes.
A flat listing could miss both, the new one behind its cursor and the old one gone ahead of it.
The prefix is never empty, so a listing by prefix shows it.

**When something is missing.**
An unknown key under `<C>refs/` leaves the cell whole.
So does an origin whose state is lost while only forks that hold nothing refer to it.
If a live fork needs the lost state, the pass fails and says so.

**Outside the cell**, a pass reads the parent's checkpoint at the origin, for a fork with none of its own; the head that a fork being made depends on; and tombstones.
It writes only the retirement of the cell's own reference.
It never lists outside the cell, so its cost does not grow with any other cell.

### Sweeps

`cladefs-gc` sweeps every cell of a bucket, 16 passes at once by default, finding the cells by delimiter listings a page at a time.
Its memory is bounded by the passes at once, not by the bucket.

Any number of processes sweep a bucket at once.
A pass holds its cell by the lease, for 600 s unless it renews it.
Another process leaves a cell that is held, and one that a pass went over since its own sweep began: without the second rule, a process behind another would pass every cell again.
A process that dies holds its cells until their leases expire.
A pass that outlives its lease is fenced by the next, and deletes nothing.

`--dry-run` writes nothing, not even the lease, and prints what a pass would delete.
`--explain CELL` says what keeps a cell's objects.
The [operator's manual](../operating.md#explaining-collection) has the rest.

**Time.**
Fencing goes by epochs, never by a clock.
Reader pins do go by one: their reader stops well before the collector calls them stale ([version readers](version-readers.md)).
Windows and leases go by the **bucket's clock**, never the host's: a lower bound of the backend's, from the dates of its responses, carried on by the host's monotonic clock less 500 ppm of drift.
So a window closes late, never early, and a host whose clock is fast neither starves other sweeps nor holds cells too long.
It assumes the backend's clock does not go back.
The probe refuses a bucket whose clock is more than 10 s off the dates it gives objects.

### Passes that skip

Most cells are idle between sweeps.
A pass records a digest of its listing in the lease as it ends: every key, size, date, ETag and version, but the lease's own.
The next pass whose listing has that digest ends there.
An idle cell costs a sweep a GET and a LIST, and no write.

That is as safe as a pass in full, because a pass's decision is a function of what it reads:

- What it reads under the prefix is in the listing.
  A new state, a take, a reference written or retired, each changes it.
- A parent's checkpoint at an origin, which it reads elsewhere, is written once, and is kept by this cell's reference.
- Whenever a pass went by anything else, it records no digest, and the next goes in full: a fork being made (its parent's head decides), an ephemeral cell (a tombstone decides), an origin found lost.
- Reader pins go stale with no change to the listing, so a look checks the dates it lists.

The lease also records what the cell takes, by kind of object, which `cladefs-gc --usage` sums by tenant without listing them.

*Not done:* caching the states of origins in the bucket.
Idle cells, where most origins are, are skipped whole, and a cached state would have to be checked against the listing for a newer checkpoint.

### Dead cells removed whole

Sandboxes make and delete 10^4 to 10^6 cells a day, so a dead cell must leave nothing behind.
A pass removes one whole, its record then its lease, when:

- its record says deleted, and no reference is left under it;
- its record is of a cell that **was made**: a root (`Made::Root`) or a finished fork (`Made::Clone`).
  Such a record is created once, by its maker, under an ID that is never given again, so nothing makes it anew;
- nothing else is left: no mark of a reference retired, which a slow host may still write again, and no key it does not know.

The lease goes last, so that a pass that stops between finds the lease and finishes.
A writer that still held the cell finds its record gone at its next acknowledgement, and is fenced; what it uploads late is garbage for a later pass.

What stays, for good: a record that a deletion made because it found none (`Made::Own`), and that of a fork given up on before it was made.
Each stops a create or a late reference from bringing back a cell whose data is gone.
So does the mark of such a fork's reference, and with it the parent's record, once the parent is deleted.

The Stateright model checks this with these invariants (`crates/spec_models/src/bucket.rs`, model `BUCKET_REMOVALS` among others):

| Invariant | What it says |
|---|---|
| `RemovedStayGone` | no cell removed whole has a live head again |
| `DeletedUntaken` | no host holds a cell open for writing, its taking standing, whose head is deleted or gone |
| `ReferencesStand` | every live fork has its reference |
| `ReferencesNamed` | every reference is named by its child's record or by a fork under way, or is marked: none is left that nothing retires |
| `ReferencesRetiredMarked` | a reference that stands though it was retired has its mark, so the next pass deletes it |

A deleted record, and then its absence, is all that fences a cell's late writers: there is no separate fence object to keep.

## Testing

Each rule named above is a switch in `bucket_cell::rules`, which only tests turn off.
Its comment names the mutation of the model that removes it, if the model has it: with the rule off, the model must find a counterexample, which is what shows that the rule is needed.

- **The model**, `crates/spec_models/src/bucket.rs` (Stateright), checks the protocol exhaustively in small worlds: takes, commits, versions, forks, deletions, passes and crashes.
  Losing data shows as `NoAckedLost` (an acknowledged commit missing) or `NothingNeededGone` (an object deleted that a live cell, a version or a fork reads).
  `reader_pins.rs`, `peer_wal.rs`, `ephemeral.rs` and `cell_handover.rs` beside it check their own protocols.
  Run `bazel test //crates/spec_models:bucket_spec_test`, or `//crates/spec_models:all_specs`.
- **The simulation** runs real daemons and collectors against a simulated bucket, under one seed, with faults in the bucket, the disks and the network, and hosts killed ([doc-24](<doc-24 - Full-stack-deterministic-simulation-N-daemons-one-seed.md>)).
  What the model takes for one step and the code does in many (a listing's pages, a recovery's reads) is the simulation's to check.
