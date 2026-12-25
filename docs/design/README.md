# Design documents

What the code can't say for itself: the protocols and formats that cross a process, a host or a version, and why they are as they are.
Code cites them as `doc-N`.

| Document | What |
|---|---|
| [doc-4](<doc-4 - Virtio-extent-store-device-specification.md>) | The extent store device's specification, for whoever writes a driver or a VMM. |
| [doc-7](<doc-7 - Object-storage-how-the-host-keeps-branches-in-S3-and-GCS.md>) | How cells are kept in a bucket: objects, commits, fencing, forks, versions and collection. |
| [doc-16](<doc-16 - Per-tenant-encryption-at-rest-tenant-KEKs-cell-KEKs-vdisk-DEKs.md>) | Encryption at rest: keys, KMSes and shredding. |
| [doc-24](<doc-24 - Full-stack-deterministic-simulation-N-daemons-one-seed.md>) | The simulation of whole daemons under one seed. |
| [doc-28](<doc-28 - Frozen-formats-every-later-build-reads-every-frozen-version.md>) | Which formats are frozen, and how a new version of one is made. |
| [peer-wal.md](peer-wal.md) | `Fsync::Wal`: commits replicated to a backup peer. |
| [version-readers.md](version-readers.md) | What keeps a version's objects while another host reads them. |
| [writer-inline-cleanup.md](writer-inline-cleanup.md) | What a writer deletes itself, and what it leaves the collector. |

The files keep their first names, which commits and the board link to, where the words in them have changed since (a "branch" is now a cell; see [the glossary](../glossary.md)).

## Retired documents

Comments and commits still cite documents that were deleted once the code, or what replaced them, said it all.
They are in git's history, as true as on the day they went: read one for why something was built, never for how it works now.

```sh
git show --format= --diff-filter=D 835c27d46 -- "docs/design/doc-26 - *"
```

Of what cladefs still has in some form (deleted in `835c27d46`):

- **doc-9:** Why every guest fsync seals, and what of a DAX seal is on the commit path
- **doc-11:** Upgrading cladefs in production
- **doc-12:** The fsync durability contract
- **doc-13:** Copy-on-write DAX
- **doc-14:** Local disk as the bucket's write-ahead log and cache: one storage engine
- **doc-15:** What the tests exclude, and why
- **doc-18:** Versions: fast, cheap named states of vdisks and cells
- **doc-19:** One log per cell: a cell is one branch, its vdisks slots of it
- **doc-20:** A cell has one kind
- **doc-22:** Disk governor: the host's disk as a managed resource
- **doc-23:** Cells across buckets: a bucket per cloud region, forks that span them
- **doc-25:** Ephemeral cells: host-local children of a version, migrated live
- **doc-26:** Part slabs, quarantine scoped to what was staged, and copy on write in the VM process
- **doc-27:** Writers compact, a keyless collector, and one head object
- **doc-30:** libmachine's architecture
- **doc-31:** libmachine's decisions, as it made them
- **doc-33:** Commits acknowledged by a read: the head split into a taking record and per-epoch state
- **doc-34:** Cloud Storage over gRPC: every gs:// request, zonal buckets, and the simulation

Of what it no longer has, the guest's Fxfs above all (deleted in `b0677b1db`):

- **doc-1:** libkrun virtio-fs server interface
- **doc-2:** Guest-owned metadata: Fxfs in the guest kernel over a virtio extent store
- **doc-3:** TASK-26.1 spike: porting Fxfs into the guest's Linux kernel
- **doc-5:** Lessons from XFS, ext4 and btrfs for the guest's Fxfs
- **doc-6:** Delayed metadata in the guest's Fxfs
- **doc-8:** Live read-only followers of a mounted Fxfs
- **doc-10:** Shared volumes: Fxfs volumes over read-only bases
- **doc-17:** Spending frontier tokens on quality: what the forefront does, and what fits cladefs
- **doc-21:** Replicated commits: a majority of hosts' disks before the bucket
- **doc-29:** Fast WAL commits: appendable object storage without load-bearing local state
- **doc-30:** Returning created files' guest page cache to the host
- **doc-32:** lazy shared memory regions, directed by the back-end
