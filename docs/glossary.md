# cladefs

Linux ext4 on cladefs's custom DAX block device (`/dev/vext0`, `BlockDevice`), backed by immutable extents its host keeps for it and maps straight from the host's memory (DAX), one copy shared by every VM of a clade.
This is the project's glossary: the words to use, and the ones to avoid.

## Language

### The clade

**Clade**: A base and every fork grown from it, at any depth.

**Guest**: The VM's Linux kernel and what runs on it, including its `virtio_extent` driver and ext4 mounts.
_Avoid_: VM (when the kernel is meant), client

**Host**: What runs VMs, their VM processes and one extent daemon, and ends as one.
In production it is a pod of a Kubernetes Deployment, replaced and never repaired: its disk ends with it, and the pod that comes instead is another host ([operating.md](operating.md#production-a-host-is-a-pod)).
_Avoid_: hypervisor; node (the machine a pod runs on); "host" for a test host (say **test host**)

**Fixed host**: A host that is a machine of its own and keeps its disk from one extent daemon to the next, as a test host, a build worker or a developer's Mac does.
Each daemon there is a new host all the same: of what the last one left it uses the part cache alone.

**VM manager**: The program on a host that starts its VM processes and calls its extent daemon's control API: `sandbox-host` in production.
It ends with its host.
_Avoid_: control plane, orchestrator

**Control plane**: The service outside the hosts, which outlives them all.
It sets how many there are, decides which VM runs on which, gives placements their fencing tokens, and keeps the hand-over records.
_Avoid_: VM manager; control plane for the extent daemon's gRPC API (say **control API**)

**VM process**: A process hosting a VM and its devices.
Firecracker hosts one VM per process on Linux.
A libmachine process on Apple Silicon can host several VMs.
_Avoid_: VMM (when the process is meant), jail

### Extents and the device

**Extent store device**: The virtio device (`virtio_extent`) whose disk mode (`VIRTIO_EXTENT_F_DISK`) presents the cell's block device to Linux as `/dev/vextN`.
The guest sees disk offsets.
The host manages extent IDs.
_Avoid_: extent device (fine in passing)

**Extent**: An immutable piece of data, written while open and never again once sealed.
_Avoid_: blob, object (an object is the bucket's)

**Extent ID**: The name of an extent: the cell that wrote it and the sequence number it gave it.
_Avoid_: key, ref (a ref names blocks of an extent)

**Sequence number**: The part of an extent ID the writer advances as it mints extents.
_Avoid_: seq

**Segment number**: Which segment of a writer's epoch, in its key `<epoch>.<segment>`.
_Avoid_: seq, sequence

**Mint**: To make a new extent ID locally, with no request.

**Sequence floor**: The lowest sequence number a writer may mint from: the start of its epoch's range.

**Open extent**: An extent from its first write until the barrier after that write seals it.

**Seal**: What a barrier does to every extent open before it: makes it immutable, and mappable.
_Avoid_: seal for encryption (say **encrypted**), close, freeze

**Barrier**: A request ordering every request completed before it ahead of every one submitted after; `COMMIT` is the usual one.

**Commit**: A barrier that also records the cell's new root; the unit a cell is opened at.
_Avoid_: flush, sync (a sync waits for a commit's level)

**Root**: The one mutable record of a cell: where its metadata starts.

**Free**: The writer's telling the extent store an extent is no longer referenced.
The disk guest discards logical blocks instead.
_Avoid_: delete, trim, discard

**Orphan**: A written extent left allocated without a reference after a crash.

### DAX

**DAX window**: A range of guest physical addresses.
With `F_DISK`, each offset names the same byte in the disk image.
The window bounds online growth.
Firecracker uses a same-ID backend-served pmem device (`F_PMEM_WINDOW`).
On Apple Silicon, libmachine uses the extent device's own shared memory region (`F_DAX`).
_Avoid_: window alone where another window could be meant

**Map**: To associate a range of a DAX window with data or zeros.
The raw extent protocol's `MAP` names sealed extents.
A disk guest accesses its window directly.

**Install**: The first touch of a named page, which puts it into the VM process's memory.

**Prefault**: Having KVM map installed pages ahead of the guest's accesses.
_Avoid_: map ahead, pre-fault, pre-faulting

**Private page**: A window page the VM owns, copied on the guest's write or by `PRIVATE`, at the same address, named by no extent.
_Avoid_: dirty page (dirty is the guest's view), COW page

**private_max**: The host-page limit on private memory for the extent device's own DAX window.
On macOS it defaults to the full disk window.
Linux's pmem-backed disk uses a separate reclaim target (`[memory].disk_private_bytes`).

**Rebind**: Mapping a private page back to the sealed extent its writeback wrote, sharing it again.
_Avoid_: map back

**Dirty run**: A contiguous span of pages the guest disk driver reports as modified in a `COMMIT_DIRTY` request.
The request can travel over the device's vsock stream or a negotiated `F_COMMIT_VQ` virtqueue.

**Second stage**: The translation from guest physical addresses to host memory.
KVM follows mappings in the VM process on Linux.
On macOS, libmachine installs mappings through Hypervisor.framework.
_Avoid_: stage alone

### The extent daemon

**Extent daemon**: The service that owns the physical memory, extent cache and open cells.
It can run as a standalone process or as an embedded daemon.
_Avoid_: server, remote; `cladefsd`, its name on the command line, in its module, protocol and files

**Embedded daemon**: The extent daemon running inside another program's process, one per process, shared by that process's VMs (`libcladefs`, used by machined unless configured for an external daemon); `cladefsd` is a thin binary over it.
Its devices connect to it in process, through a socket pair with no listener or path.
_Avoid_: in-memory daemon, local daemon

**Daemon client**: A VM process's connection to the extent daemon, through which its extent device has an open cell.
_Avoid_: remote, remote store, store

**Tenant**: An owner of cells, who is granted a VM socket, an arena, memory and disk limits, and keys of its own.
_Avoid_: customer, account, user

**Tenant ID**: A tenant's one identifier, a 64-bit number, in the bucket and every API alike.
_Avoid_: tenant name

**Default tenant**: The tenant whose ID is 0: the daemon's own socket's, and public bases'.
_Avoid_: tenant 0, common tenant, no tenant

**Grant**: Giving a tenant its own VM socket, for the VM manager to put in the tenant's jails.

**Tenant scope**: The path and access a VM socket may use while the daemon holds the cell for writing.
An authorized cell is a name checked against that socket's grant.

**Confinement** (`crates/confine`, board 17799): What a host process that parses a tenant's input does to itself once its files are open: every thread held for good to its role's seccomp allowlist (no path, no connection, no other process).
Also what its spawner does to it: no environment but diagnostics, no descriptor not handed over, no new privileges, death with its parent.
The gofer and the export helpers are confined.
`--unconfined` is a test's opt-out.
A helper's `SandboxMode` says whether it confines itself, or on macOS enters Seatbelt.
_Avoid_: jail (the VM manager's per-VM chroot and user)

**Physical memory**: The daemon's memory, in arenas of shared memory, from which every cached and mapped page comes.
_Avoid_: PMM, page pool

**Arena**: One shared memory object of physical memory, one per tenant plus the default one.

**Arena choice**: Where an opening can cache pages of its own extents.
It names the tenant's arena, allows only the default tenant and public cells, or bypasses the cache and forbids mappings.

**Slab**: The 1 MiB unit of an arena, a part's size, at an offset of its memory object: a part in the extent cache holds a whole one, or a run of a small slab's pages (`cladefs_core::slabs`).
A whole slab freed may be kept as a **spare**, populated still, for the next whole part.
_Avoid_: chunk, frame

**Staged** (a slab, to a VM process): Named to the VM process's window by a `STAGE_MAP` since the slab was filled: the VM processes its quarantine waits for.

**Eviction token**: What an evicted part's slot holds while one eviction, which alone holds the slab, takes it from the windows (`cache::EvictionToken`).

**Relief**: Eviction of cached pages for an arena starved at its cap.

**Shared reclaim**: The kernel swapping cold memory out to zram at the governor's request, the daemon's or its VMs', whichever is the coldest (`governor::reclaim`).
_Avoid_: TMO, VM reclaim (it takes the cache's pages too)

**Harvest**: The governor's eviction for good of the extent cache's parts the kernel swapped at least half of out as cold.

**Quarantine**: Where a freed slab waits until no VM process may still map it: until each VM process it was staged to acknowledged what took it away, or died.

**Wedged** (a VM process): One the daemon killed that has not exited `KILLED_EXITING` after, as in uninterruptible sleep or a frozen cgroup (board 8535): what the quarantine holds for it comes back only once it exits, if ever, so shrinks and relief count it held, not on its way.

**Governor**: What bounds the daemon's one memory budget, which every cache of its holds under; and, the disk governor, what bounds each host disk's: the open cells first, the part cache what they leave.
Every daemon's memory is governed; nothing turns it off.

**Ceiling** (of the governor's): The most a daemon's caches may hold however much memory its host has free (`[memory].bytes`; without it, all of the host's memory).
The governor allows less as the host runs short, down to the floor, and the bounds of the daemon's work (uploads, dirty pages) are scaled to it.
_Avoid_: fixed budget, fixed mode, governed mode (there is no other)

**Host disk**: A filesystem the daemon keeps cell directories or the part cache on, one however many of its directories are opened: what its cell directories and part cache hold, counted, and what the disk governor allows them.
_Avoid_: volume, device (but for its `MAJOR:MINOR` label)

**Footprint**: What a cell directory's files take of its host disk, counted as the open cell writes them: each file's length in 4 KiB granules, once however many names it has.

**Allotment**: A granted tenant directory's footprints summed, with the tenant's disk limit, weight and share.

**Reserve**: What an open cell's own work may still add for what was written, never refused: its commits copying it, its logs holding it, its framings copying it.
Its rule is its cell's kind's: a cell kept in the bucket frames in copies, an ephemeral cell in place, which reserves next to nothing (`footprint::Reserve`).
Admission weighs a write with it.

**Charge**: What a footprint is weighed at against its host disk's allowance and its tenant's limit and share: what it takes, its reserve, and its writes admitted not yet landed.
What `StatCell` says a cell costs.
_Avoid_: committed (a commit's)

**Headroom**: What a governor leaves free of the memory, or of a host disk: room for others between its looks.

**Spare**: What a host disk's cell directories leave of its allowance, taken, reserved and admitted: what the part cache keeps of it, and what new writes are admitted into.
_Avoid_: room (a segment's free space alone)

**Extent cache**: The daemon's pages of sealed extents, in physical memory, shared by every window that maps them.
_Avoid_: cache alone, page cache

**Part cache**: A host's disk copies of the bucket's objects' parts, no tenant's.
_Avoid_: cache alone, NVMe cache, object cache

**Cell page cache**: The pages of a cell directory's data files cladefs holds itself, in place of the host's page cache.
_Avoid_: page cache alone (that is the kernel's)

### Cells, cell directories and the bucket

**Bucket**: The object storage holding the uploaded state of bucket-backed cells.
_Avoid_: remote, object store, S3

**Bucket number**: The 16-bit number the high bits of every cell ID a bucket gives carry (`bucket_cell::identity`): 1 in every formatted bucket.
Neither 0, the cells tests name, nor 65535 is a bucket's.
_Avoid_: bucket ID (the identity object's random ID), bucket index

**Root bucket**: A formatted bucket, by its number, 1 (`identity::ROOT`).
_Avoid_: bucket 0

**Registry** (of buckets): The object at a bucket's root that records the bucket itself: its number, random ID and details (provider, cloud region, URL, endpoint, KMS, master key's ID), never a key or a credential.

**Cloud region**: A cloud provider's geographic region, which a bucket's registry records for it.
What bounds peering is a **peer site**, not a region.
_Avoid_: region alone (ambiguous with a virtio shared memory region), zone

**Peer site**: A locality, datacenter, or private network domain (`[peers].site`, e.g. `home-lan`, `vultr-cdg`) within which hosts sharing a bucket peer over mTLS TCP (`GetPart`, live migration; plain TCP with `[peers].insecure_disable_mtls`).
Hosts in different peer sites sharing a bucket never peer over TCP; they share cells through the bucket alone.
Empty/unset is the default unscoped site.

**Home bucket**: The bucket a host keeps its cells in (`[bucket].url`).
A host has one, and reaches no other.
_Avoid_: local bucket

**Formatting** (a bucket): Preparing an empty bucket to hold cells (`cladefsctl format-bucket`, or its first allocator), writing its identity, registry, and initial `metadata.json`.

**Storage version**: The one number for every stored format of a build (`formats::gates`, doc-28), raised by one with any change of one.
A build reads from its oldest to its current, and writes its current and the one before, if it reads that.
_Avoid_: format version for it (a family's own, a **Format**'s)

**Ratchet**: The storage version a bucket's hosts write (`storage` in its `metadata.json`), which only rises; and, on a host, its copy, which every writer asks (`formats::Ratchet`).
The operator raises it with `cladefsctl ratchet`, once every host runs a build that reads it (`[bucket] ratchet = "manual"`, the default); under `"latest"` a host raises its home bucket's to its build's current as it boots.
_Avoid_: gate, format gate (the text object `formats`, retired)

**Bucket metadata** (`metadata.json`): A bucket's JSON root object (`bucket_cell::metadata`): its **ratchet** (`storage`) and `storage_versions`, every storage version it may hold objects of.
Readers keep fields they don't know, so a field is added with no version bump.
A bucket at a version this build doesn't read is refused; one past it that lists such versions opens with a warning, and its old cells are refused as they are read.

**Bucket's clock**: The time by the bucket's backend, which dates its objects, as a host reads it: from the dates of the backend's responses, never the host's own clock (a bucket of files or memory dates by the host's, its own).
Never ahead of the backend's, so that a window measured from an object's date closes late, never early; every collector lease and grace period is by it.
_Avoid_: now, wall clock, host time (the host's own)

**Cell**: A tenant's unit of placement, fencing, encryption and collection, with one writer at a time.
A cell has a root, a capacity and a bucket-assigned ID.
Its kind is a disk (`Kind::Disk`), a database (`Kind::Sqlite`) or a VM memory image (`Kind::Memory`).
_Avoid_: volume, disk, store

**Boot directory**: What one run of the extent daemon keeps on a managed disk, its cells' files and its Peer WAL replicas, under its boot ID (`<disk>/boot-<BOOT ID>/`).
The next daemon deletes it and never reads it; only the part cache beside it goes from one daemon to the next.
_Avoid_: store, store directory

**Cell directory**: The directory holding a cell's segments on a managed disk (`<boot directory>/cells/<TENANT>/<CELL>.<COPY>`), of one **copy** of the cell.
It is room for data that the daemon's memory points to: which of its bytes are the cell's, and where they belong, is in that memory alone (the cell's **index**), so nothing ever works out a cell from its directory.
Control RPCs identify it by tenant and cell ID.
_Avoid_: store, store directory

**Open cell**: A cell that the extent daemon has in memory (`OpenCell`), which VMs' daemon clients read and write through; where the difference from the cell or its directory doesn't matter, just the cell.
It stays open once its VM has let go of it, and a VM that comes back attaches to it as it is.
It closes, and its directory goes, once the bucket has all of it; an ephemeral one only as it is deleted or moves.

**Index** (of an open cell): What the daemon's memory has of the cell beside its data: what the cell holds and where that is, in its directory or the bucket.
A hand-over sends it with the cell's files.
_Avoid_: store

**Host lease**: A per-process challenger-writes liveness protocol (`hosts/<id>/{ping,pong}`, storage 15 / bucket layout 47) paired with `Record::open_host` on persistent cell heads.
Each `cladefsd` process polls its `ping` key with conditional GETs (zero steady-state PUTs) and writes `pong` with its open `(cell, epoch)` set only when challenged, allowing online tools such as `cladefsctl sweep-storage` to skip live open cells and reclaim crashed hosts' `open_host` markers after a timeout.
A sweep names itself in `open_host` while it takes a cell, by an ID nobody answers for, so that a later sweep finishes what a killed one left.

**Block device**: A cell's contents as an array of logical blocks backed by extents (`block_device::BlockDevice`).
A disk cell can hold an ext4 or a raw image; one made before 2026-12-26 may hold an XFS, which still opens, with a warning.
SQLite and VM memory cells use the block device directly.
_Avoid_: file set (retired 2026-11-21, board 5790), volume

**Version**: A read-only state of a bucket-backed cell, made by its writer with a local commit.
Other hosts can fork it once it has been uploaded.
Only the writer can make or drop versions.
_Avoid_: checkpoint (recovery's)

**Version reader** ([design](design/version-readers.md)): An authorized handle to one named version (`VersionReader`, `cladefsd::versions`).
Readers on a host share immutable state by bucket, cell, version ID and exact origin.
Each open holds an expiring **reader pin** (`ReaderPin` + `PinKeeper`) and rechecks the trusted name and permission, even on a cache hit.
Dropping the name or withdrawing a share stops new grants.
The pin refreshes in the background within its local monotonic lease (`PIN_LIVE`), lasts through outstanding reads, mapping teardown and handoff to a provisional local fork's hold, deletes on last drop, and is reaped automatically by `cladefs-gc` after `PIN_STALE` (10 min) on crash or outage.
Cached metadata alone grants no access and keeps no objects alive.
_Avoid_: reader incarnation

**SQLite extension**: `libsqlite_cladefs_ext.so` (`crates/sqlite_cladefs_ext`, board 16879): a SQLite loadable extension any program's SQLite loads, registering the VFS `cladefs`, whose databases are `Kind::Sqlite` cells of the host's running daemon, opened as a VM process opens a cell, their pages the daemon's cache's mapped into its memory.
The program grants each cell through a C function (`sqlite_cladefs_grant` for the cell's writer; `sqlite_cladefs_grant_readonly` for one of its uploaded versions, read-only, with no placement, fencing token or head write) and opens it by the name the grant gives (`file:NAME?vfs=cladefs` or `file:NAME?vfs=cladefs&mode=ro`), a capability no SQL can make up (board 16904).
_Avoid_: plugin, driver (the program's SQLite binding's), embedded (the daemon in the caller's process, `create_embedded`)

**Reader pin**: A disjoint, expiring per-reader GC pin (`<C>refs/<at>/reader-pins/<run>`, `Kind::ReaderPin`, board 16957) written by a read-only open of an uploaded version (`ReadOnlyCell`) or a **version reader** (`VersionReader`).
Refreshed periodically by the reader daemon (~every 3m20s against a 10-minute bucket-clock TTL, `reader_pin::PIN_STALE`) and deleted on close; keeps the snapshot's state at `at` (and a deleted cell's head) alive across `cladefs-gc` sweeps without modifying the cell's head, and is reaped automatically by `cladefs-gc` after 10 minutes if a reader host crashes.
_Avoid_: lease (a collector lease)

**FUSE disk file**: On Linux, a `Kind::Disk` cell shown as a regular file on the daemon's FUSE mount, `MOUNTPOINT/TENANT/CELL/volume.img` (`[fuse].mountpoint`, `cladefsd::fuse`, board 16153): its disk image, read and written as the cell's head, beside `cell.json`, what the cell is.
Opening it opens the cell in the daemon's process as its writer; its last file let go of closes it.
A consumer can loop-mount the file.
_Avoid_: FUSE mount alone, volume, disk image alone (the cell's contents, whatever serves them)

**9P export**: A `Kind::Disk` cell (live writable or read-only, or an immutable version, read-only through its **version reader**) the daemon exposes remotely over 9P2000.L (`Serve9p` / `Stop9p` / `List9pExports`, board 16073) through a sandboxed `cladefs-unkernel-dax` helper process, an `unkernel` Wasm/Linux VM (`wasm2c`, `unkernel_host::W2cProcessVm`, boards 16258, 17372: seccomp-confined, no inherited environment, killed with it) sharing the daemon's DAX page cache, mounted by remote Linux hosts or Firecracker guests (`mount -t 9p`).
One that fails (its helper exits, its guest stops answering) is torn down at once (board 17375).

**NFS export**: A `Kind::Disk` cell (live writable or read-only, or an immutable version, read-only through its **version reader**) the daemon exposes remotely over NFSv4 (`ServeNfs` / `StopNfs` / `ListNfsExports`, board 16074) through a sandboxed `cladefs-unkernel-dax` helper process, as a 9P export is, running Linux `knfsd` and sharing the daemon's DAX page cache, mounted by remote Linux hosts (`mount -t nfs4`) or macOS hosts (`mount_nfs -o vers=4`).

**Fused guest**: An `unkernel` helper's guest built the rekernel way: the Linux `arch/wasm` kernel in its unikernel mode (`CONFIG_KW_UNIKERNEL`) and the guest program it runs (`cladefs-guest`, whose subcommands `lisafsd`, `9pd` and `nfsd` are the servers), compiled to wasm64 against unkernel's musl and linked into one module, which `wasm2c` compiles ahead of time with ThinLTO and PGO.
A guest program's system call is a call into the kernel, and no Arm code runs (AGENTS.md bans `kwemu` guests).
_Avoid_: unikernel alone (unkernel's word, which also names its Node runner), kwemu guest

**Shared version**: A version other tenants' cells may fork.
_Avoid_: public (public is a base's)

**Fork**: A new cell made from a version of another, sharing its extents, in O(1).
Local on the version's host; on another host it needs the version uploaded first.
_Avoid_: clone (git's alone), restore (a VM snapshot's alone)

**Parent** / **Child**: The cell a fork came from, and the cell it made.
Dropping a version that has children keeps its data until they go.

**Ephemeral cell**: A host-local cell kept on one host's disk alone, never uploaded, with no versions of its own: either forked from a parent version in a bucket (with `<child>head` recording `ephemeral_owner` and one `<parent>refs/<at>/<child>` reference) or standalone (parentless, e.g. a host-local ephemeral memory cell with no bucket reference).
It belongs to one VM for as long as it lives: it moves with that VM to another host, by hand-over, and can't be stopped, suspended or opened by another VM process.
It ends with its daemon, and otherwise only as it is deleted.
It is ephemeral until then.
_Avoid_: local cell (`local_cell` is the extent store's crate, Local a level), scratch, overlay, upper

**Half promoted**: Of a cell whose promotion a build before 2026-12-26 began and didn't end.
To **promote** an ephemeral cell was to turn it into a persistent one under the same ID; no build does it any more (`dead-ends/in-place-promotion-of-ephemeral-cells.md`).
Its record says `promoting`: it is ephemeral while no state of it holds a segment, and persistent once one does.

**Hand over**: Moving a cell between hosts during live migration by one conditional write of its record, for ephemeral and bucket-backed cells alike.
The source stops the cell and makes an **offer** of it; the target **stages** a copy, all its files and its index; the target's **move** writes the record, naming its own copy.
Until the move the cell is the source's, after it the target's.
After it the source **finishes** the hand-over (`FinishCellHandover`), removing the copy it left; before it, a hand-over can be **aborted** (`AbortCellHandover`), which leaves the cell at its source.
A hand-over is of one cell; a VM's cells move at the same time, by one each: some may move and others not, which the VM manager puts right.
_Avoid_: take (a bucket cell's, by its head), failover

**Copy** (of a cell): One local directory of a cell, `<CELL>.<COPY>`, under a random ID it is made with and keeps for good.
The ID of one that a hand-over's target makes says which plan it was made for, by a digest in its lower half.
The cell's record names the one that is the cell; any other is what a hand-over left, for `FinishCellHandover`, the **sweep of copies** or `DropCell`.
_Avoid_: replica (Peer WAL's), incarnation (a host's), staging directory

**Offer** (of a cell): What a hand-over's source says of the cell it stopped, good for one move: its copy, and how many writes its record has had (`swaps`).
Any write of the record ends it, the move itself, an abort's and an opening's on the source among them, and so does the end of the source's daemon, which has it in memory.
_Avoid_: reservation, ticket (post-copy's), grant (pre-copy's)

**Unattended** (an open cell): One that no VM has, which closes once the bucket has all its commits: its VM let go of it, or a hand-over brought it here and its VM is yet to open it.
One quiesced for a hand-over uploads nothing for some minutes, which leaves it to the hand-over, or until the daemon drains.
A drain waits for every one of them.

**Sweep of copies**: A daemon's removal of the copies that no cell's record names and no offer standing may yet move to (`cladefs_core::copies`, `cladefsd::copies`).
It removes a hand-over's leftovers at boot and from time to time, whether or not anyone finishes the hand-over; but a persistent cell's old copy stays for `FinishCellHandover` or `DropCell`.
_Avoid_: collection (a bucket's), reap

**Post-copy** (guest memory): Resuming a VM on a peer before all its RAM arrives.
The receiving memory backend reads faulting pages from the paused source and actively copies the remaining pages, including any that the guest never touches.
The control plane waits for completion before letting the source end.

**Host migration**: Moving the running VMs off a host before it ends, as every host in production does.
It is the control plane's alone: cladefs moves each cell by a hand-over of its own, and each VM's RAM by post-copy, and knows neither which are one VM's nor which VMs are to leave.
The control plane fences scheduling, limits how many VMs move at once, and lets the source daemon stop once the last has left.
The daemon's drain comes after, and decommissioning the host is a separate step.
_Avoid_: evacuation; drain (the daemon's alone, which moves nothing)

**Decommission** (a host): The control plane's saying a host is gone for good, which writes its incarnation's tombstone in the bucket so the collector abandons that incarnation's ephemeral cells and refuses new forks from it.
_Avoid_: forget (a shredded tenant's or cell's keys), evict

**Origin**: The cell, closed segment number and writer epoch of a version's cut.
A fork names this origin as its parent state.
The collector groups references by cell and closed segment number.
A version reader must also check the epoch against the trusted name.

**VM snapshot**: A VM's saved state and the record needed to restore it.
A persistent snapshot names versions of its disk and memory cells.
Before a cross-host restore, wait for `SyncCell` on each.
One with an ephemeral cell is for that cell's move to another host alone: the VM resumes there, or goes on where it is.

**Base**: A cell VMs boot forks of, such as an imported container image.
_Avoid_: template, golden image

**Public base**: A base whose pages every tenant's forks share, in the default arena.

**Read evidence**: What forks of a version read of it as they opened, each tenant's apart: a **recording** is one fork's, every MiB of the version's extents its guest read in its first 15 s and when it first did, an object beside the version, written again as it grows, every second, so that a fork whose host is gone seconds after it opened leaves what it read (TASK-702.2, board 16943).
A VM's guest's reads count, and a host-mounted image's device reads (a FUSE disk file's), ephemeral forks' alike: every fork predicts from the forks of its version before it.
The collector deletes it with the version, once a week old, and past its tenant's newest 8.
A persistent disk cell records its own boot beside it, in its image's 64 KiB chunks, as its extents change under them.
_Avoid_: working set, boot profile

**Prediction**: What a version's next fork will read, as its tenant's newest recordings say: every unit any of them read, the earliest read first.
A host fetches it into its part cache as the fork opens, behind the guest's reads, then reads it from there into the extent cache, as the guest's page-ins would (board 6225); but for a host-mounted image (an embedded cell, a FUSE disk file's), whose device reads around the extent cache, its opening says so, and the host fetches it into the part cache alone (board 16958).
The host counts how well each boot was predicted as it goes, every second (TASK-702.3, board 16958).
One read of no recordings is not kept: the next fork reads it again (board 5337).

**Head**: A reader's view of a cell (`layout::Head`): its **taking record** joined with its newest **state** — what made the cell, its keys, who writes it, the commit it ends at, its checkpoint, and its versions.
Taking the record is taking the cell.
The record carries `wal_peer` (`Option<WalPeer>`), naming the backup peer `(epoch, incarnation, addr)` holding un-uploaded `Fsync::Wal` commits ([Peer WAL](design/peer-wal.md)).

**WAL loss declaration**: An immutable object at `lost-wal-volumes/<uuid>` in the bucket, authorizing all cells attached to that backup peer incarnation to recover from their uploaded state after double-node loss.
The operator must confirm the peer is permanently lost first.

**Peer WAL**: Process-scoped `f = 1` primary-backup WAL replication (`local_cell::peer_wal`, [design](design/peer-wal.md)).
A writer replicates each `Fsync::Wal` commit over mTLS peer gRPC (`PeerWalStream`) to one backup peer's process-scoped `O_DIRECT` local NVMe scratch (`<disk>/peer-wal/`, wiped on startup with a fresh RFC 9562 UUIDv7 **peer WAL incarnation**), recording `(epoch, incarnation, addr)` in `<C>head.wal_peer`.
Controlled backup `SIGTERM` drain uses make-before-break `B1 -> B2` handoff with zero `fsync` pause.
_Avoid_: Fast WAL (removed object-storage WAL, board 16674), POSIX WAL (retired live ring buffer), WAL volume (retired EBS/PVC WAL), durable volume, local log (a cell directory's per-cell commit log)

**Taking record**: A cell's one mutable head object (`<C>head`, `layout::Record`): what made it, its keys, its epoch, holder and token, and the epoch its first claim opened; updated conditionally on the version last seen only on a take (the claim), deletion, or attaching/swapping/detaching `wal_peer`.
_Avoid_: head (for the object alone), lease

**State** (of an epoch): What a writer acknowledged, as of one moment: its end, the runs of the epochs closed before it, its checkpoint, versions and versions dropped (`layout::EpochState`, `<C>e/<epoch>/state/<n>`); written once, one at a time, by its epoch's writer alone, and counted once a GET of the taking record after it finds that writer's taking.
A reader acts on states only when the record's epoch is the newest state's (**trusted**).
_Avoid_: snapshot, checkpoint (recovery's)

**Epoch path**: `<C>e/<E>/`, where every cell's per-epoch objects live: its segments, checkpoints, extents stored on their own, and states, so that buckets list only by prefixes ending in `/`, as directory buckets (S3 Express One Zone, GCS Rapid) do.
Ephemeral cells store local segments at epoch 0.
_Avoid_: directory (for an epoch path), folder

**Writer**: The one holder of a cell's taking record, which alone commits to it and makes and drops its versions.
_Avoid_: owner, leader, primary

**Take**: To become a cell's writer by swapping its taking record to the next epoch (the **claim**); the take then freezes where the epoch it goes on from ends, recovers, writes its first state and reads the taking record (the open), acknowledging nothing before.
That claim is the writer's **taking**.
_Avoid_: lease, acquire

**Epoch**: The number of a taking: a writer's of a cell, a placement's, a pass's of its collector lease.
_Avoid_: epoch for a commit's number, generation

**Commit number**: Which commit of a cell, as an open cell's stats name it.
_Avoid_: epoch

**Placement**: A host's holding of a cell, under a fencing token.
_Avoid_: copy (a version's), holder; placement for where an open extent goes or which arena pages are in

**Halted**: Of an open cell: stopped for good after a panic went through it (`EIO`) or its tenant or cell was shredded (`EACCES`).
_Avoid_: fenced

**Fencing token**: The number a placement holds, greater than every earlier placement's, so a host cut off cannot take its cells back.

**Segment**: Sealed extents packed in commit order, with a footer saying what each commit did; an object in the bucket.

**Open segment**: The segment an open cell is writing, raw, with its log of commits.

**Write-ahead log**: In the cell directory, the closed segments awaiting bucket acknowledgement.
_Avoid_: log (the log is an open segment's)

**Own extent**: An extent large enough to be an object of its own rather than part of a segment.
_Avoid_: large extent

**Framing**: Turning a closed segment into the bucket's object format: parts, footer, table and trailer.
_Avoid_: packing, sealing

**Part**: A 1 MiB unit of an object, compressed, encrypted and fetched on its own.

**Recovery limit**: The most a backup peer holds of a cell (`local_cell::peer_wal::RecoveryLimit`): 1 GiB, or 256 MiB until its bucket is at storage 14.
Past it, an `Fsync::Wal` commit waits for the bucket.
256 MiB is what a taker of a build before 2026-12-25 reads at most; later ones read any amount.
_Avoid_: lag bound (how far behind its commits a cell's uploads may be, whatever its peer holds)

**Upload**: Putting a write-ahead log's segment into the bucket.

**Acknowledged**: Of a segment: counted by a GET of the taking record, sent after the segment and every one before it returned, finding the writer's taking still, so the bucket has it and it may leave the cell directory.
_Avoid_: acknowledged for a VM process's taking in window changes (say **confirmed**)

**Lag bound**: How far a cell's uploads may fall behind its commits before commits wait: until its disk is under pressure and its tenant past its share of it.
No count of commits or bytes bounds it.

**Checkpoint**: A cell's state as of a segment, in the bucket, so opening the cell reads from it rather than from the beginning.

**Relocation**: A writer's commit copying live extents of its own cell's sparse segments into its open segment, acknowledged like any other commit: compaction, done by writers alone (`local_cell::relocations`).
_Avoid_: moves, cleaning

**Inline cleanup**: A writer deleting its own cell's dead data objects (segments, own extents, checkpoints, and superseded per-epoch states) during its uploader's checkpoint round, and clearing predecessor-epoch leftovers its take's freeze already listed once its first state counts (`bucket_cell::cleanup`, `[bucket].inline_cleanup`).
Uses the collector's shared `CellData` decision against a counted state and a post-count delimiter listing of `<C>refs/`; never runs on a commit's reply path and never touches keepers, taking records, evidence, or other cells.

**Collector**: The asynchronous backstop that deletes from the bucket across all cells, and the only thing that removes dead cells, retires references, reaps stale reader pins, trims read evidence, or cleans objects dead before a cell's current take; it copies nothing and holds no key.
**gc** is its short name, in its binary (`cladefs-gc`), keys and metrics.
_Avoid_: cleaner

**Pass**: One run of the collector over one cell, under its collector lease.

**Retaining path**: What keeps a bucket object through a pass, from a head, named version or standing reference to the data or recovery metadata it needs.
Several paths can keep the same object.

**Sweep**: A pass over every cell of a bucket.

**Collector lease**: What fences one cell's passes from each other.
_Avoid_: lease alone (cells' writers have no lease), gc lease

### Durability

**Ordered**: The daemon has captured the changes in order.
The default guest flush policy (`FSYNC_LEVEL_ORDERED`) allows a reply before the upload.
A crash of the daemon, like the loss of its host, loses what wasn't uploaded.

**Wal**: The guest flush policy (`FSYNC_LEVEL_WAL`) that waits for Peer WAL replication (`Record::wal_peer`) to one backup peer's process-scoped local NVMe (or falls back to object storage if no backup peer is reachable) without blocking on object-storage writes in the steady state.
Survives any single-node loss; controlled backup shutdown performs zero-pause `B1 -> B2` handoff.
_Avoid_: WAL volume (retired)

**Uploaded**: A commit acknowledged by the home bucket.
`SyncCell` waits for the cell's commits as of the call.
Guest disk flushes, including those from `sync`, carry no upload request.
_Avoid_: durable

**Boot ID**: A random odd non-zero 64-bit number (`bucket_cell::Host::boot_id`) minted fresh in memory on every daemon startup, never persisted across restarts, and printed in base 32 everywhere (`base32_id::Short`).
One boot ID identifies the daemon across host leases (`Record::open_host`, `hosts/<boot_id>/{ping,pong}`), Peer WAL backup stores (`WalPeer::incarnation`, `lost-wal-volumes/<boot_id>`), and ephemeral cells (`Record::ephemeral_owner`, `ephemeral/<bucket>/<boot_id>.decommissioned`), and it names the daemon's **boot directory**, so nothing that a daemon had of its cells outlives it, Peer WAL replicas and ephemeral cells included.
Erlang's node creation; BookKeeper's cookie.
_Avoid_: cookie (Erlang's is a shared secret for authentication), generation, lease ID, separate incarnation IDs

**Crash bound**: The suffix of changes that the end of a daemon or its host can lose.
It reaches back to the last upload, or for Wal to the last commit its backup peer has.
Ordered alone gives no fixed time guarantee, as uploads can fall behind.

**Lost commits** (`local_cell::LostCommits`): Commits a cell answered for and closed without, its host still up, as its disk refused them for good or a deletion had no use for them.
The host remembers them by the cell's directory, and takes what is left there for the cell only once a VM goes on from it, as after a crash.

**Drain**: The daemon's bounded shutdown on SIGTERM.
It stops new work, closes open cells and waits for bucket-backed uploads.
It moves no VM and disconnects those left, so host migration comes before it.
It reports failure on timeout.
Ephemeral changes stay local.

**Format**: The version an on-disk, bucket or wire format names.
A **frozen** family's (doc-28) every later build reads from its oldest on, converting on read; one not frozen, its reader refuses every other.

**Frozen** (a format family): One whose golden corpus is under `formats/` (doc-28): every later build reads every version of it from its oldest on, and a change is a new version, never an edit of an old one.
Each family's oldest is its version of 2026-12-22, or the one it froze at since.

### Encryption

**Tenant KEK**: A tenant's key in the KMS, which never leaves it and wraps its cells' KEKs.

**Cell KEK**: A cell's key, wrapped by its tenant's KEK, wrapping its DEK.

**Cell DEK**: A cell's data key, under whose subkeys its objects are encrypted.

**Encrypted**: Of a cell or object: held under its tenant's keys.
_Avoid_: sealed (sealing is extents'); its opposite is **unencrypted**, or in the clear

**Shred**: Making data unreadable by destroying the key that wraps it: a tenant's KEK, or a cell's wrapped KEKs.

**Forget**: A host's dropping the keys of a shredded tenant or cell, fencing its open cells.

### Testing and measurement

**Test host**: A Linux machine used for tests or measurements through hotbed.
_Avoid_: host alone

**Job**: One hotbed command on the test host: **work** (builds, tests) or a **measurement** (`hotbed run --bench`, alone on its cores).

**Run**: One job on the test host, in a workspace of its own.
_Avoid_: run for a case's repeats or a GitHub run, unqualified

**Case**: One guest test, which boots VMs and checks what they did.
_Avoid_: test alone

**Suite**: The cases a tag selects.

**LangSmith's pin**: The commit LangSmith runs.
_Avoid_: pin for a toolchain, Firecracker release or tool version (say **pinned version**)

**A/B**: Two commits measured in interleaved rounds, each a **side**.

**Round**: Each side of an A/B once, interleaved.

**Repeat**: One of a case's runs when a soak runs it many times (`repeat-K.json`).
_Avoid_: round

**Control**: A case with no cladefs in it, whose movement shows the test host drifted.

**Budget**: What a daemon's design bounds a cost to (memory, disk written, CPU per MiB), which a case fails past.

**Soak**: A long case under faults, such as the bucket soak's slow, full and failing bucket.

**Fault window**: A bounded stretch in which a test fails a host's system calls (descriptors out, a disk full, failing or stalled) or its bucket's link (black-holed, reset, answering 5xx or 429, stalled), then lets them answer, and checks that every path works again with no restart (`fault_injection`, `bucket_cell::fault_proxy`, board 15000).
_Avoid_: window alone, which is a **DAX window**

**Nightly suite**: The guest cases tagged `nightly` in [the registry](../guest/tests/test_cases/src/lib.rs).
_Avoid_: nightly alone

**Perf nightly**: The bench host's measurement of main's DAX paths each night, on CI's nightly build, compared with the night before's, a metric worse past its **gate** filed as a task ([profiles/NIGHTLY.md](../profiles/NIGHTLY.md), `scripts/perf_nightly.py`, hotbed schedule `perf-nightly`).
Its records are **nights** in R2, not the repository.
_Avoid_: nightly alone

**Gate**: How much worse than the night before a perf nightly metric may get before it is a regression: twice the spread its **noise records** showed, 3% at least.

**Noise record**: One of several records of one build measured back to back, from whose spread **gates** are set.
_Avoid_: round, which is an A/B's

**Cells per host** (a cell a host holds): The number of concurrent VMs on forks of a base that a single host can sustain within its resource and latency budgets.
The guest cases that measure density are listed in [measurements](testing.md#measurements).

**Hunt**: The nightly CI workflow hunting bugs with seeds and faults the push CI doesn't reach.

**State tuple**: An abstract state a fuzz target reports it reached (an operation, its outcome, a cell's abstract state before and after, the failures in force), whose novelty keeps an input in the fuzzer's corpus as a new edge does, and whose rarity steers which input is mutated next (`fuzz_engine::state`, board 18362).
_Avoid_: phase (a segment's life)

**Mutant**: A deliberate change that a test must catch.
A **hand mutant** is a patch paired with named tests that must fail when it is applied.

**Spec mutation**: A Stateright model (`crates/spec_models/`) with one rule removed, whose invariant violation the model checker must find.

**Dead end**: An approach tried and given up on, kept with why.

**Wrong theory**: A dead end that was a diagnosis, not an approach.

## Ambiguities

Words that meant several things.
Say the qualified form.
These choices bind code identifiers too (types, protos, env vars, binaries), not prose alone.

- **seal**: extents' alone; encryption is **encrypted**, in code too.
- **remote**: retired, in code too; say **bucket** or **daemon client** (`[bucket].url`).
- **store**: retired for a cell on a host, in code too (2026-11-21, board 5622): its directory is the **cell directory** (`cell_dir`), the cell opened from it an **open cell** (`OpenCell`), and else just the **cell**.
  Left to the **extent store**, the component (`local_cell`, the daemon's storage).
  A CPU's is a **write** (a **store instruction** where a syscall's write could be meant).
  The cell directory's files (`store`, `store.deleted`), some metric names and proto fields keep the word.
- **volume**: retired.
  A cell's array of blocks, with no filesystem, is its **block device** (`block_device::BlockDevice`).
  `lost-wal-volumes/` and a disk root's `volume.sb` keep the word.
- **snapshot**: say **VM snapshot** for a saved VM.
  A cell's named state is a **version**; the daemon's counters are **stats** (no `GetSnapshot`).
- **version**: a cell's past state alone; a format's is its **format**, a tool's a **pinned version**.
- **epoch**: a taking's number alone.
  A commit's number is a **commit number**, in StatCell's `committed`, `LocalCell::last_commit_held` and the trace's `cladefs.commit`.
- **fence**: being cut off by a later taking alone (a writer, a placement, a collector pass).
  An open cell stopped after a panic or a shred is **halted** (`cladefs_core::halt`).
- **lease**: only the collector's; writers have none since TASK-407.
- **durable**: names no level; name the guarantee (**Ordered**, **Wal** or **Uploaded**), in code too (`COMMIT_UPLOADED`, the trace's `cladefs.level`).
- **blob**: retired; an extent is never a blob, nor a bucket's object.
- **cache**: the extent cache, the part cache, the cell page cache, the host's page cache.
  Name it, including in configuration (`[disk].part_cache`, `[disk].cache_cap`).
- **region**: qualify **cloud region** and **shared memory region**.
- **format**: a format's version alone (**Format**).
  Making a bucket a root is **formatting** it.
  Name the filesystem when creating one.
- **base**: a cell VMs fork.
  The WAL's is its **start**.
  **Generation** is keys' alone.
- **Fxfs** / **cladefs** in the guest: Fxfs is Fuchsia's filesystem, from which cladefs's first guest was ported, since retired.
  The guest driver is `virtio_extent`.
  Name the filesystem mounted on `/dev/vextN` (ext4).
- **mutation**: in testing, say **mutant** or **spec mutation**.
- **stage**: the second stage alone.
  A segment's life is its **phase**; a commit's durability, its **level**.
- **pin**: LangSmith's commit is **LangSmith's pin**; a toolchain's or tool's is a **pinned version**; what keeps a version's data from the collector while it is read is a **reader pin**.
- **round**, **run**, **job**, **repeat**: as defined above, not interchangeably, in code too (`CLADEFS_E2E_REPEATS`, `repeat-K.json`).
- **room**: a segment's free space alone.
  A tenant's is its **in-flight** budget (`SetTenantInFlight`); a peer stream's, its **credit**.
- **type names**: two types of one name are one concept; unrelated ones get names of their own (`RingView`, `TableFooter`, `TABLE_BLOCK`).
- **nightly**: the bench host's is the **perf nightly**, the guest cases' the **nightly suite**, Rust's **Rust nightly**.
  Prose only: names stay.
