---
id: doc-4
title: Virtio extent-store device specification
type: specification
created_date: '2026-10-13 22:18'
updated_date: '2026-12-24 12:00'
---
# The virtio extent-store device

The interface between a guest's kernel and the host's extent store.
The guest's half is `guest/linux/drivers/virtio_extent`, whose uapi header, `include/linux/virtio_extent.h`, and [protocol.rs](../../crates/cladefs_core/src/extent_requests/protocol.rs) state the wire.
The VMM's half is `crates/virtio_extent`, which every VMM hosting the device shares: cladefs's Firecracker (`vendor/firecracker`) on Linux and libmachine on macOS.
The extent daemon serves the requests (`crates/cladefsd/src/server/stream.rs`).

## Purpose

Efficient access to object storage from within a guest's kernel.
It is a paravirtual device in place of a stock block device so that the host's caches are shared: the host keeps what VMs read in its memory and on its NVMe, and shares it between every VM on the host for every extent they have in common, such as forks of one VM or VMs of one base image.
A guest maps shared pages straight from the host's memory (DAX), and reads that miss there go to the host's NVMe before object storage.

The device has two modes:

- **A disk** (`F_DISK`, The disk): the DAX window is the cell's block device, byte for byte, which stock ext4 mounts from `/dev/vextN`.
  This is what guests run.
- **Raw extents**, without `F_DISK`: the guest mints extents, reads, writes and frees them, and maps them into the window.
  The driver's self-test uses it, and a local process speaks the same requests to the extent daemon over a ring (`cladefs_core::extent_requests`).

## The model

The cell holds **extents**: immutable pieces of data, each named by an ID its writer mints.
In disk mode the extent daemon is the writer, storing the block device's data and metadata in them.
In raw mode the guest is.

- **IDs.**
  An extent ID is 128 bits: the cell's 64-bit ID, which the host assigns when it creates or forks the cell, and a 64-bit sequence number that the writer advances.
  Minting needs no request, and IDs never collide across forks or hosts.
  The last sequence number, `u64::MAX`, names no extent.
- **Write-once.**
  An extent is written, in pieces if its writer likes, until the next barrier.
  The barrier seals it, and it never changes again.
  Writing a sealed extent is an error.
- **Freeing.**
  The writer frees an extent once nothing refers to it.
  The host deletes it once every cell that has it has freed it.
- **The root.**
  Each cell has one mutable record: the root, which names where its metadata starts.
  A commit can set it.
- **Capacity.**
  Capacity is a quota the host reports.
- **Forks.**
  A fork is a cell with a new ID, its parent's root, and every extent its parent had.
  It reads inherited extents, mints under its own ID, and frees only its own claim on what it inherited.

### Decisions

Settled in a design review on 2026-10-13.
A sparse 2^48-byte address space was tried first ([dead end](../../dead-ends/sparse-address-space-device.md)): it kept offsets, free space and a device size, from which the host had to reconstruct what to pack, share, fork and delete.
Extents are what object storage, a shared page cache, forks and garbage collection all work in.

| Decision | Choice | Rejected |
|---|---|---|
| What a writer names | Extents, any size | Fixed-size chunks (3FS, JuiceFS); guest-built log segments, which need a cleaner in the guest |
| How extents become object-store objects | **Hybrid:** small extents are packed, in commit order, into segment objects; extents of 4 MiB and up are objects of their own | One object per extent, or per block of one (JuiceFS), where every small file is at least one PUT; packing everything, which makes cleaning copy large files |
| Mutability | Write-once, sealed by the next barrier | Appendable extents; extents the host versions |
| IDs | Cell and sequence, 128 bits | Host-granted 64-bit ranges; content hashes |
| Freeing | By the writer, of whole extents: dead parts stay stored until the extent dies or its data is rewritten | Freeing byte ranges; the guest reporting live ranges for the host to trim |

## Device

- **Device ID:** `0x4658` ("FX"), outside the virtio IDs OASIS assigns.
  The transport is virtio 1.x over PCI alone: an `F_DAX` window is a 64-bit BAR of the device's own, which `VIRTIO_PCI_CAP_SHARED_MEMORY_CFG` capabilities describe, as MMIO can't.
- **Byte order:** every field is little-endian.
- **Queues:** none, but for the one of `F_COMMIT_VQ`.
  Requests go over a vsock stream (Stream transport).
  The PCI device carries the configuration space, its change interrupts and, with `F_DAX`, the window.

### Version

The configuration's first field, `version`, is the device's protocol version, `VIRTIO_EXTENT_VERSION`, 10.
A change to any request, flag, feature, configuration field or what it means makes a new one: a driver and a device of different versions refuse each other rather than serve with what both happen to know.
The driver reads `version` first, as it probes, and refuses a device of another, naming both (`-EPROTONOSUPPORT`).
No version moves the field.
A VMM restoring a snapshot refuses one whose device was of another version, as its guest's driver goes on as of that one.

### Features

The features are no negotiation: they say what the device is configured as.
A driver takes every feature the device offers; the device refuses its activation otherwise (`DEVICE_NEEDS_RESET`, both named in the VMM's log), and the driver fails its probe on seeing so after `DRIVER_OK`.

| Bit | Name | Meaning |
|---:|---|---|
| 0 | `VIRTIO_EXTENT_F_DAX` | Shared memory region 0 is the DAX window (The window). Without `F_DISK`, `MAP`, `UNMAP` and `PRIVATE` work on it. macOS only: cladefs's Firecracker refuses it. |
| 2 | `VIRTIO_EXTENT_F_WRITE_COMMIT` | `WRITE` takes `WRITE_COMMIT`: a commit follows the write. |
| 3 | `VIRTIO_EXTENT_F_RESIZE` | The configuration holds `capacity` and `asked`, which change while the device runs (Resizing); the guest answers a shrink with `RESIZED`. |
| 4 | `VIRTIO_EXTENT_F_FREEZE` | `FREEZE` works (Snapshots). |
| 6 | `VIRTIO_EXTENT_F_FREE_MANY` | `FREE` takes `FREE_MANY`: its data names more extents to free. |
| 7 | `VIRTIO_EXTENT_F_MAP_MANY` | `MAP` takes `MAP_MANY`: its data holds more maps. Offered with a window that is no disk. |
| 8 | `VIRTIO_EXTENT_F_MAP_PREFAULT` | `MAP`, and each of its further maps, takes `MAP_PREFAULT`: the guest accesses the pages next. Offered with a window that is no disk. |
| 11 | `VIRTIO_EXTENT_F_STATS` | The configuration holds `stats_asked`, which changes while the device runs: the host asks for the guest's stats, which it answers with `STATS` (Stats). |
| 13 | `VIRTIO_EXTENT_F_PMEM_WINDOW` | The DAX window is a virtio-pmem device's memory, the `window_len` bytes at `window_start` (The window). Never offered with `F_DAX`. |
| 15 | `VIRTIO_EXTENT_F_GRANT` | The guest may hold a grant of the host's before it writes, which `RESERVE` asks for (The grant). |
| 16 | `VIRTIO_EXTENT_F_DISK` | The window is the cell's block device, byte for byte (The disk). Offered with `F_PMEM_WINDOW` (Linux) or `F_DAX` (macOS). |
| 17 | `VIRTIO_EXTENT_F_COMMIT_VQ` | Virtqueue 0 takes a disk's ordered commits (The commit queue). |
| 18 | `VIRTIO_EXTENT_F_READ_ONLY` | The disk is an immutable version of a cell: the guest registers a read-only block device. |
| 32 | `VIRTIO_F_VERSION_1` | Required. |

Bits 1, 5, 9, 10, 12 and 14, request types 11 to 15, and `MAP`'s flag bit 0 belonged to retired features.
None is reused.

### Configuration space

```c
struct virtio_extent_config {
	le32 version;             /* VIRTIO_EXTENT_VERSION, 10: first in every version (Version) */
	u8 tag[36];               /* the device's name, 1 to 36 bytes, NUL-padded */
	le32 block_size;          /* 4096: the alignment of offsets and lengths */
	le32 map_alignment;       /* the alignment of ranges of the window */
	le32 max_transfer;        /* the most bytes one READ or WRITE moves: 8 MiB */
	le32 max_root;            /* the most bytes the root holds: 4096 */
	le64 cell;                /* the cell's ID: the first half of every extent the guest mints */
	le64 max_extent;          /* the most bytes one extent holds: 64 MiB */
	le64 capacity;            /* F_RESIZE: the cell's capacity, as INFO's */
	le64 asked;               /* F_RESIZE: the shrink the guest is asked to take, or 0 */
	le64 private_max;         /* F_DAX or F_PMEM_WINDOW: the most bytes of private pages the
	                             window holds at once */
	le64 stats_asked;         /* F_STATS: the host's latest ask for the guest's stats, or 0 */
	le32 stream_port;         /* the host's vsock port the guest's requests go to */
	le32 reserved;
	u8 stream_token[16];      /* what each of the stream's connections begins with */
	le64 window_start;        /* F_PMEM_WINDOW: where the window is in guest physical memory */
	le64 window_len;          /* F_PMEM_WINDOW: its bytes */
};
```

`map_alignment` is the host's page size for a pmem window, and 4096 for an `F_DAX` window, on hosts of 16 KiB pages too.
While the device runs, only `capacity`, `asked` and `stats_asked` change.
A restore may also change `cell`, `stream_port` and `stream_token`.

The host reserves nothing for private pages: they are the VM process's memory, and the VM's own limits bound it.

### Resizing

The host resizes a cell while its guest runs (`cladefsctl resize`, through the extent daemon).
It grows it at once, sets `capacity`, and raises a configuration change.
A disk grows as The disk says, and never shrinks while attached.

A raw-extent cell's shrink needs the guest, whose filesystem may have reserved more than the cell holds: the host sets `asked` and raises a configuration change; the guest answers with `RESIZED`, whether it took it; the cell shrinks only then, never below what its extents hold.
The host waits 10 s for the answer.

### Stats

The host reads what its extent daemon, each VM process and each guest counted (`cladefsctl stats --json`, the control API's `GetStats`).
With `F_STATS`, the device asks the guest for its part: it sets `stats_asked` to a new number and raises a configuration change; the guest answers with `STATS`, naming the ask, its data its stats as UTF-8 text, `VIRTIO_EXTENT_MAX_STATS` (64 KiB) at most: lines of a name and a value, a number or a histogram's numbers between commas (`NAME_hist`).
An answer answers the asks before it too, as the guest may see only the latest.
The driver answers with no text unless a filesystem registered what to say (`virtio_extent_set_stats`); ext4 registers nothing.
The host waits 2 s for the answer, and reports the guest as not having answered past it.
The device asks only once the driver acked `F_STATS`, and until it resets.

### Stream transport

The guest sends every request over a vsock stream it connects to the host (CID 2) at `stream_port`.
The extent daemon serves the stream itself, the VMM's stock vsock device copying it between guest memory and the daemon, so requests need no virtqueues in the VMM.
Each request is framed, after the connection's first 16 bytes, the configuration's `stream_token`:

```c
struct virtio_extent_stream_req {
	le64 tag;       /* the driver's: names the reply, unique among those in flight */
	le32 readable;  /* bytes that follow: header, arguments, data, root */
	le32 writable;  /* bytes the device writes: data, then the response */
};

struct virtio_extent_stream_reply {
	le64 tag;       /* the request's */
	le32 written;   /* bytes that follow: its `writable`, or 0 if it wrote nothing */
	le32 reserved;
};
```

Replies come in any order.
A reply of nothing written fails its request with `EIO`.
A request past the protocol's bounds (more to read than any request has, more to write than any returns, or no room for a response) closes the stream: nothing after it could be read in step.
Barriers order requests by completion.
The daemon stops reading a stream that has 256 requests or 64 MiB in flight until some are answered.

The guest's processes can connect to the host's ports too: the daemon serves only a connection that begins with the token, a new random one each time the device's VMM makes the device or reopens its cell, which only the guest's kernel reads, and closes any other once its 16 bytes don't match or don't come within a second.
Connections awaiting their token are bounded (8 at once); those beyond are closed.
A connection that presents the token supersedes every one before it, which the daemon closes, and is served only once the requests read from them are answered: the guest connects again only once it gave up its old connection, and a request it sends again must not race the one it sent first.
The driver reads `stream_port` and `stream_token` again each time it connects.

A stream whose connection is lost, as a vsock device resets every connection when its VM is restored from a snapshot, connects again (tried for a second, as a vsock device that reset refuses connections until its guest heard of the reset).
The driver asks again for the grant it held, then sends every request in flight again, each whole.
So every request may be sent twice, and the second must change nothing more.
For all but `WRITE` that holds as they are, as the guest never has two window requests over the same pages in flight.
A `WRITE` again writes the same bytes to an extent still open, as the guest sends a barrier only once the writes it orders completed.
A `WRITE` whose first send sealed its extent (`WRITE_COMMIT`), or that another's `WRITE_BARRIER` sent again sealed, would fail `EPERM`: so a `WRITE` of the bytes a sealed extent of the guest's own cell already holds at its offset succeeds, changing nothing, and its commit, if it carries one, is made.
Another cell's extent is refused whatever it holds.

A request cut short as a connection ends is not answered, so that its guest sends it again.
When three connections in a row are lost before any reply, or the driver can't connect, it fails every request in flight, and every one after, with `EIO`, as when the host's daemon goes (When the host's daemon goes).
A snapshot holds no stream, as its listener's path is each VM's own: its restore gives it (cladefs's Firecracker: the load's `cladefs_overrides`, `stream`), and a restore without one is refused.

### The window

The DAX window is guest-physical memory whose contents the host sets.
It is one of two kinds:

- **`F_PMEM_WINDOW` (Linux).**
  The window is a stock virtio-pmem device's memory (device ID 27): the `window_len` bytes at `window_start`, where the pmem device's configuration's `start` says its memory is, so that the window needs nothing of the VMM's own.
  The guest can't tell the device from any other pmem device, so the VMM lists each window's start on the kernel's command line, `virtio_extent.windows=START,...` (32 at most), and cladefs's driver claims the pmem devices it names before `virtio_pmem` would, which binds the rest.
  The driver sends the pmem device no flushes.
  cladefs's Firecracker pairs them by ID: an extent device whose VM has a pmem device of its ID that its memory backend serves (`size_mib`, no `path_on_host`) has that device's memory as its window.
  The extent daemon serves the window through the VM's memory backend, with no exit to the VMM.
  The daemon refuses a stream for such a window that is no disk (`ENOTSUP`).
- **`F_DAX` (macOS).**
  The window is shared memory region 0, whose size the transport gives, as virtio-fs's does.
  The VMM maps it in its second stage (`HvfSecondStage`) as the daemon says.

Every window page is one of three: a sealed extent's page, which every window that maps it shares; zeros; or a **private page**, the VM's own, which no extent names.
A write to either of the first two makes it private, holding what it held, at the same address, mapped writable: nothing the guest maps moves, and no guest page table changes for a write.
Windows whose writes landed in open extents were tried and given up ([dead end](../../dead-ends/writable-dax.md)).

An `F_DAX` window holds at most `private_max` private pages: a write past them is refused, and the VM stops (libmachine's `Error::AccessRefused`).
A guest of raw extents keeps under the bound by writing back: its dirty pages' bytes, read from the window, are `WRITE`s to new extents, then a commit; once a commit seals those, it rebinds the pages to them with `MAP`, which frees the private pages.
A commit changes nothing in any window.

### The disk

With `F_DISK`, the window is the cell's block device (`block_device::BlockDevice`), byte for byte: its byte N is the disk's byte N, and the guest reads and writes it in place, with no extents of its own.
The driver makes a disk of it (`/dev/vextN`, `disk.c`), whose window's dax_device is its DAX host, so that a stock filesystem mounts it, with `-o dax` too.
`vext0` is kept for the device tagged `root`.
Bios are copied to and from the window through the kernel's own mapping of it.
Only filesystem DAX needs the window's `struct page`s, which are made one memory section at a time as they are reached, so a window can be far larger than the disk at no cost up front.

On Linux the daemon serves the window through the VM's memory backend, as it serves guest memory: each node of the image is mapped as the guest first touches it, its extents' pages the daemon's, shared until a store copies one into a private page.
A new image is sized to the cell's capacity or the window, whichever is less, rounded down to whole host pages, and reads zeros; an existing image must be whole host pages and fit the window (`EINVAL`).

- **`INFO`**'s `capacity` is the disk's current size.
  The driver asks it before it makes its disk.
- **`COMMIT`**, of no root, commits the disk. With `COMMIT_DIRTY` it names what the guest wrote
  since its last commit, as runs of the window:

  ```c
  struct virtio_extent_dirty_run {
  	le64 offset;
  	le64 len;
  };
  ```

  The driver keeps the dirty set, from its bios and from the pages filesystem DAX flushes, so that
  the host write-protects nothing to learn it and a store costs no fault but its page's first copy.
  A commit carries 64 KiB of runs at most (4096); a flush of more is several commits. The daemon
  copies the runs out of the window and answers an ordered commit once they are queued in order, or,
  for a cell whose fsync level waits for its WAL, once that has them. The guest's vCPUs run
  meanwhile. The guest can lie only to its own cost: runs outside the disk are
  refused, and pages never touched are left out.

  The driver holds its bios' copies off while a commit is in flight, so that a block a bio wrote is
  in a commit whole or not at all. Stores through DAX may tear, as on pmem.

  A flush (`REQ_PREFLUSH`) and a write with `REQ_FUA` are each a commit. A write with both, such as
  a journal's commit block, goes in one commit with the writes before it if their runs fit; if not,
  those are committed first, so that the commit block never lands ahead of what it commits.
- **`UNMAP`** discards the whole pages it names: they read zeros from then on, in the window at once and in the image once committed.
  Until a commit, the daemon holds the discards as separate ranges, 65,536 of them at most for a disk, as a guest needn't ever commit.
  One of a range that holds nothing, in the window or in the image, is done at once and is none of them, as most of a filesystem's trim is.
  It refuses one more with `EAGAIN` and leaves its pages as they were; one that meets a range held is joined to it, and never refused for this.
  The driver then commits, with what was written before, and asks again, so that a trim of a fragmented disk is whole.
  A driver without this leaves such a block untrimmed, which ext4 and XFS take for a discard that failed, not for an error of the disk.
- `STATS` works as ever.
  Every other request is refused (`EINVAL`).

**Growing.**
Growing an attached disk (`ResizeCell`, `cladefsctl resize`), by whole host pages up to the window's length, raises the cell's capacity, resizes the image and the window without disturbing dirty pages, and raises a configuration change; the driver asks `INFO` again and grows its disk, so that the filesystem can grow online (`resize2fs`).
Past the window is `EINVAL`, and a shrink `ENOTSUP`.

**Reclaiming private pages (Linux).**
Pages the guest wrote stay private after they are committed.
Once a disk holds more than `[memory].disk_private_bytes` of them (2 GiB by default) and the host or the VM's cgroup is under memory pressure, the daemon maps the coldest clean nodes anew from the image, down to three quarters of that.
It write-protects a batch of nodes with userfaultfd and compares their bytes with the image first, as a store through DAX is not reported until the guest flushes it: a node that differs is kept.

**On macOS** there is no memory backend or userfaultfd.
The daemon maps the image into the window in 2 MiB chunks as they are touched, a store goes to private memory in the VMM's second stage, and a commit has the VMM send back the pages written since the last one (`DISK_DIRTY`), whatever runs the guest named.
A transfer that fails fails the disk: every commit after it is `EIO`.

**Read-only disks.**
With `F_READ_ONLY` the device serves a version of a cell (`TENANT/CELL@VERSION`).
The driver refuses writes and discards itself (`EROFS`), as it does for a device whose tag `virtio_extent.ro=` lists, and the daemon refuses `COMMIT` and `UNMAP` (`EROFS`).

### The commit queue

With `F_COMMIT_VQ`, the device has one virtqueue, of 64 descriptors, which takes ordered commits of dirty runs with no vsock round trip.
cladefs's Firecracker offers it for a writable disk whose window its memory backend serves.
The VMM hands the queue to the extent daemon, which serves it on a thread of its own.
A chain is:

```c
struct virtio_extent_vq_commit_req {    /* device reads, then nr_runs dirty runs */
	le32 flags;     /* COMMIT_DIRTY, alone */
	le32 nr_runs;
};

struct virtio_extent_vq_commit_resp {   /* device writes, in one descriptor, the chain's last */
	le32 status;    /* 0, or an errno */
};
```

The driver sends one commit at a time here, of as many runs as fit a page (255).
It sends larger commits, and every other request, over the stream, and stops using the queue if the stream fails.

## Requests

```c
struct virtio_extent_id {
	le64 cell;
	le64 sequence;
};

struct virtio_extent_req {
	le32 type;
	le32 flags;
	le64 unique;          /* the driver's own, for tracing */
};

struct virtio_extent_resp {
	le32 status;          /* 0, or an errno */
	le32 reserved;
};
```

| Type | Name | Arguments | Data |
|---:|---|---|---|
| 1 | `READ` | `struct virtio_extent_id id; le64 offset; le32 len; le32 reserved;` | device writes `len` bytes |
| 2 | `WRITE` | `struct virtio_extent_id id; le64 offset; le32 len; le32 root_len;` | device reads `len` bytes, then, with `WRITE_ROOT`, `root_len` bytes: the new root |
| 3 | `FREE` | `struct virtio_extent_id id;` | none; with `FREE_MANY`, device reads `struct virtio_extent_id`s |
| 4 | `MAP` | `struct virtio_extent_id id; le64 offset; le64 len; le64 window_offset;` | none; with `MAP_MANY`, device reads `struct virtio_extent_map_entry`s |
| 5 | `UNMAP` | `le64 window_offset; le64 len;` | none |
| 6 | `COMMIT` | `le32 root_len; le32 reserved;` | device reads `root_len` bytes: the new root, if `COMMIT_ROOT`; with `COMMIT_DIRTY`, `struct virtio_extent_dirty_run`s |
| 7 | `ROOT` | none | device writes `max_root` bytes, and `struct virtio_extent_root_len` |
| 8 | `INFO` | none | device writes `struct virtio_extent_info` |
| 9 | `RESIZED` | `le64 capacity;` (the `asked` it answers); flag `RESIZED_TOOK` (bit 0): it took it | none |
| 10 | `FREEZE` | none; flag `FREEZE_FROZEN` (bit 0): frozen, else thawed | none |
| 16 | `PRIVATE` | `le64 window_offset; le64 len;` | none |
| 17 | `STATS` | `le64 asked;` (the `stats_asked` it answers) | device reads the guest's stats, text, the rest of the request's data (Stats) |
| 18 | `RESERVE` | `le64 grant;` (the grant asked for, whole) | none (The grant) |

A flag its type doesn't know is refused (`EINVAL`) before anything is served.
A disk serves `INFO`, `COMMIT`, `UNMAP` and `STATS` alone, as The disk says; what follows is raw extents' use.

### `WRITE`

Writes `len` bytes at `offset` in extent `id`.
Both are multiples of `block_size`, and the end is within `max_extent`.

- The extent must be the guest's own (its cell is `cell`), and open.
  The first write creates it.
- An extent's length is the end of its furthest write.
  Blocks within it that were never written read as zeros.
- The data is in the cell, and visible to reads and mappings, when the request completes.
  It is committed with the commit after it (see Ordering and durability).
- With `WRITE_BARRIER` (bit 0), the write follows a barrier, as if a `COMMIT` were submitted just before it.
- With `WRITE_COMMIT` (bit 1, which needs `F_WRITE_COMMIT`), a barrier follows the write, as if a `COMMIT` were submitted once it completes, uploaded with `WRITE_UPLOADED` (bit 2), as with `COMMIT_UPLOADED`; the request completes once that commit does.
  It seals the extent written too: a journal write that ends a sync is one round trip rather than two.
- With `WRITE_ROOT` (bit 3), that commit also sets the cell's root, as `COMMIT_ROOT` does, to the `root_len` bytes after the data (at most `max_root`).
- `WRITE_UPLOADED` or `WRITE_ROOT` without `WRITE_COMMIT` fails with `EINVAL`.

**Sealing.**
An extent is open from its first write until the first barrier submitted after a write to it completes.
That barrier seals it.
Every write to an extent must therefore complete before the next barrier is submitted.

### `RESERVE` and the grant

A host's disk is shared: when it fills, the host can't take a guest's writes, whatever room the cell's capacity leaves.
Refusing them as they come would refuse the guest filesystem's own journal writes too, which a filesystem can't recover from.
With `F_GRANT`, the host is asked for room ahead instead: a **grant**, the most bytes the cell may hold, as `INFO`'s `used` counts them.

- **`RESERVE`** asks for a grant of `grant` bytes, whole, the ceiling, not an increment, so that one sent again changes nothing more.
  `0` once the host holds room for it; `ENOSPC` if its disk, or its tenant's limits, have none, the grant as it was.
  Fewer than it holds give room back; `0` none.
  Past the cell's capacity, its capacity.
- **Writes within the grant** (what the cell holds, writes in progress included, no more than it) are never refused for room.
  A write past it is admitted as one without a grant is, and may be refused `ENOSPC`.
- **The guest** budgets every reservation of its filesystem against the grant, and asks for more before a reservation finds too little, where it may wait: a `RESERVE` refused is then its filesystem's own `ENOSPC`, at a reservation, where it refuses cleanly.
  One `RESERVE` at a time, so that a smaller one never arrives after a larger.
- **The host** holds what the rest of the grant would take of its disk, filled with new extents, on the cell's footprint, until writes take it or the grant goes; the grant goes when the cell closes, not when a stream reconnects.
  The driver asks a reopened cell for it again as it connects, unless the guest froze since.

### `READ`

Reads `len` bytes at `offset` in extent `id`, the cell's own or one it inherited.
Both are multiples of `block_size`, and the range lies within the extent's length.
A `READ` sees every `WRITE` completed before it was submitted.
Writes to the window reach no extent: they are in private pages until the guest writes them.
Reading an extent the cell doesn't hold, one never written or one freed, fails with `ENOENT`.

### `FREE`

Frees extent `id`: nothing in the guest's filesystem refers to it any more.
It need not be sealed.
Freeing an extent the cell doesn't hold succeeds: after a crash, the guest frees again what it may have freed before.
With `FREE_MANY` (bit 0, `F_FREE_MANY`), the data, 64 KiB at most, names more extents, each freed as `id` is, in order: the first that fails fails the request, those before it freed, and the guest frees them all again.

- Afterwards, reading or mapping it fails.
- The host deletes it once the commit after the `FREE` is uploaded and no other cell has it.
- The guest must not free an extent while requests on it are in flight, and never mints the same ID twice.

### `MAP`, `UNMAP` and `PRIVATE`

`MAP` maps `len` bytes at `offset` in extent `id` into the window at `window_offset`.
All three are multiples of `map_alignment`, `len` is not 0, and the range lies within the window.

- The extent is sealed: a `MAP` of an open extent fails with `EPERM`.
  A guest that takes an extent for sealed while the barrier that seals it is in flight maps it again once that barrier completes.
- Loads see the extent's contents.
  What of the mapping lies past the extent reads as zeros, as blocks within it never written do.
- The mapping is read-only to the extent: a write to one of its pages makes the page private (The window), and the extent never changes.
- With `MAP_ZEROS` (bit 3), the range maps zeros, `id` and `offset` ignored.
- A `MAP` replaces whatever the window held there, freeing its private pages.

With `MAP_MANY` (bit 1, `F_MAP_MANY`), the data, 64 KiB at most, holds more maps, each a `struct virtio_extent_map_entry { struct virtio_extent_map map; le32 flags; le32 reserved; }`: the arguments of a `MAP` and its flags, `MAP_PREFAULT` and `MAP_ZEROS` alone, each mapped as a `MAP` of its own would be, in order.
The first that fails fails the request, those before it mapped, and the guest maps them all again, one by one, to learn which failed.

With `MAP_PREFAULT` (bit 2, `F_MAP_PREFAULT`), the guest accesses the pages it maps next, and the device maps those its host holds in memory ahead of its accesses.
It changes nothing the guest sees but the time its first accesses take.

`UNMAP` makes `len` bytes of the window at `window_offset` inaccessible, freeing its private pages.

`PRIVATE` makes `len` bytes of the window at `window_offset` private now, as writes would, all or none, and prefaults them.
Pages already private stay as they are.
It fails with `ENOMEM` past `private_max`, and with `EINVAL` where nothing is mapped.

`MAP_MANY`, `FREE_MANY`, `MAP_PREFAULT` and `PRIVATE` save round trips and faults, which nested virtualization makes dear.
Every VM on a host that maps the same extent maps the same host pages, which is safe because extents never change once sealed.

### `COMMIT`

A barrier: every request completed before the `COMMIT` was submitted is ordered before every request submitted after it completes.
It seals every extent written before it, and changes nothing in any window.

- **With `COMMIT_ROOT`** (bit 1), the commit also sets the cell's root to the `root_len` bytes it carries (at most `max_root`), ordered with everything before it.
  A disk refuses it.
- **With `COMMIT_DIRTY`** (bit 2), its data is a disk's dirty runs (The disk), each non-empty, aligned to `map_alignment` and within the disk, and `root_len` is 0.
  It goes with neither `COMMIT_ROOT` nor `COMMIT_UPLOADED`, and only a disk takes it.
  `EINVAL` otherwise.
- **Without `COMMIT_UPLOADED`,** the commit completes once ordered: its order is fixed.
  It waits for no level past that, unless the cell's fsync level does ([What a flush guarantees](../architecture.md#what-a-flush-guarantees)): a flush keeps its ordering, but a crash may lose a suffix.
  It waits for uploads only while the cell is further behind the bucket than its configured lag.
- **With `COMMIT_UPLOADED`** (bit 0), it completes once everything before it is uploaded, its segments acknowledged by the bucket; ordered, if the cell has no bucket.
  A device whose `cache_type` is `Unsafe` answers these once ordered too.

### `ROOT`

Reads the cell's root.

```c
struct virtio_extent_root_len {
	le32 len;          /* bytes of the root, 0 if the cell has none */
	le32 reserved;
};
```

The device writes the root into the first `len` bytes of the `max_root`-byte buffer.
A new cell's root is empty.

### `INFO`

```c
struct virtio_extent_info {
	le64 capacity;     /* bytes the cell will hold; a disk's size */
	le64 used;         /* bytes of extents it holds */
	le64 available;    /* bytes it can still take */
	le64 next_sequence; /* one more than the highest sequence number the cell has written */
	le64 sequence_floor; /* the lowest sequence number the guest may mint from */
	le64 cell;         /* the cell the guest mints extents of */
};
```

The driver gives room for all of it (`EINVAL` otherwise).
The guest takes its cell from `INFO`, not the configuration, which the driver read as it bound the device: a VM restored from a snapshot has a cell of its own (Snapshots).

`next_sequence` counts every extent the cell wrote, freed or not, and recovers with the cell after a crash.
A crash may leave extents written whose references the guest's journal lost: orphans.
After replay, the guest mints from the largest of its own next sequence number, `next_sequence` and `sequence_floor`, and frees the extents between its own and `next_sequence` that nothing refers to.

`sequence_floor` is 0 unless the cell is in a bucket, where it is its writer's range's start: IDs below it another writer may have minted.
No extent the cell holds need reach it, so the guest looks for orphans below `next_sequence` only: between its own count and the floor there may be 2^40 numbers.

### Errors

| Status | When |
|---|---|
| `0` | Success. |
| `EPERM` (1) | A write to a sealed extent, or to another cell's; a `MAP` of an open extent. |
| `ENOENT` (2) | A `READ` or `MAP` of an extent that does not exist, or was freed. |
| `EIO` (5) | The cell failed to read or write, or a disk's earlier commit failed. |
| `ENOMEM` (12) | A `PRIVATE` past `private_max`. |
| `EINVAL` (22) | An unknown type or flag, a misaligned, empty or out-of-range offset, length or window offset, an extent of the last sequence number, a feature's flag the device does not offer, or a request a disk does not take. |
| `ENOSPC` (28) | The cell, or its host's disk, cannot hold more. |
| `EROFS` (30) | The cell takes no writes: its device is read-only, another host took it, or the host is shutting it down. Reads still work. |
| `ENOSYS` (38) | A pmem window's request where the VM's memory backend serves no window of the device's. |

## Ordering and durability

Requests on the stream are applied in any order, except across barriers.
`COMMIT`s, and the barriers of `WRITE_BARRIER`s and `WRITE_COMMIT`s, divide the requests into **intervals**:

- A request completed before a barrier was submitted belongs to an interval before it.
- A request submitted after a barrier completed belongs to an interval after it.
- A request in flight while a barrier is may fall on either side.
- Writes to the window belong to no interval: they are in private pages, which no crash keeps, until the guest `WRITE`s them or a disk's `COMMIT` takes them.

After a crash of the guest, the VMM or the host, the cell holds:

- everything from the intervals before some barrier B, including the last root set before it;
- any subset of the writes and frees of B's interval, each block written whole or not at all;
- nothing after it.

That is how disks behave with barriers.
With `COMMIT_UPLOADED`, B is at least that commit.
How far B can lag the latest commit is the host's lag, bounded by its configuration.

## When the host's daemon goes

A host's extent daemon serves every VM's device on the host; the VMM holds nothing of a cell itself.
If the daemon goes, by a crash, a kill or running out of memory, each VM sees it as follows:

- **At once:** the device's connection to the daemon closes.
  Every request waiting fails, as does every one made after, with `EIO`; the DAX window's faults are no longer served.
- **The VM stops.**
  The VMM is told as the connection closes, and stops the VM, with an exit status of its own (cladefs's Firecracker: 158, `CladefsdLost`, or 160, `MemoryBackendLost`), rather than let the guest go on with a disk whose every request fails.
  Its host's VM manager sees the VMM exit, and why.
- **What the guest committed** is there as of its last upload, or, of a Wal cell, as of its last commit that reached its backup peer: everything before some barrier (see Ordering and durability), as after any crash.
  The next daemon, on this host or another, opens the cell so, and nothing from the old one's disk.
- **Nothing reconnects.**
  A device does not connect to a daemon started again: its window's mappings, its private pages, the extents it had open and its requests in flight are not recovered.
  The VM is started again, from its cell or a snapshot, by its manager.

## Snapshots

A VMM snapshots a VM with the device, and restores the snapshot, as many times as it likes, each restored VM with a cell of its own: a zygote's children, suspend-to-RAM, a VM moved to another host.
The snapshot holds the device's state and names a version of the cell.
A restore opens a cell forked from that version, or the cell the VM had, if nothing else changed it.
A VM with an ephemeral cell can't be snapshotted this way, as the cell ends with the VM: the snapshot is refused (`ENOTSUP`) before anything of the VM changes.
Such a VM can only move to another host, its cells with it.

**A disk** needs nothing of its guest: with the VM paused, the daemon commits what the window holds that the image doesn't, scanning the window's private pages rather than trusting the runs the guest reported, applies the pending discards, and makes the version.
The window's mappings are in no snapshot: a restore attaches the forked cell's image at its committed size.
A read-only disk is not snapshotted (`EROFS`).

**Raw extents** need the guest frozen, as extent IDs carry their cell, and the restored guest has in its memory the cell it had:

- **Freezing.**
  The guest's filesystem freezes first (fsfreeze): it syncs, sealing what is open, holds its background work, and sends no `WRITE`, `FREE` or `COMMIT` until it thaws; `READ`, `MAP` of sealed extents and `UNMAP` go on.
  It tells the device with `FREEZE` and `FREEZE_FROZEN`.
  Freezing writes back every dirty page and rebinds every private page to the extent that now holds it, so that the window maps extents and zeros alone.
  A VMM refuses to snapshot a device whose guest isn't frozen, and the host refuses the version while the window holds a private page, whose bytes no extent holds (`EBUSY`).
- **The snapshot** also holds what each mapping of the window maps (an extent's bytes, or zeros), which a restore maps again at the same guest physical address.
- **Thawing,** the guest sends `FREEZE` without the flag, and takes its cell from `INFO`, which it mints extents of from then on.

**Moving a live VM** makes no version: the snapshot is taken for migration, the device releases its cell, committed, and the target opens it.
If the move is abandoned, the source reopens the cell and its guest goes on.
