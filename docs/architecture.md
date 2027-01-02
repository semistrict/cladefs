# Architecture

The guest owns the filesystem.
The host owns the block device and its extents.
See the [glossary](glossary.md) for terminology, the [code guide](code.md) for source files and the [operator manual](operating.md) for configuration.

## How it fits together

```text
Linux guest     ext4 on /dev/vextN
                virtio_extent driver, F_DISK
                       │
                disk bytes in a DAX window, requests over vsock
                optional direct virtqueue for dirty commits
                       │
VM process      Firecracker on Linux/KVM     libmachine on macOS/HVF
                F_PMEM_WINDOW                F_DAX
                       │
cladefsd        disk image (BlockDevice), open cell, shared extent cache
                       │
host disk       the daemon's boot directory (cells' files, Peer WAL replicas), part cache
                       │ asynchronous upload for bucket-backed cells
home bucket     segments, cell state, versions and writer fencing
```

A disk cell can hold a raw image or a filesystem.
The first disk appears as `/dev/vext0`.
The guest's filesystem manages file names, inodes, allocation and journal replay.
Its metadata I/O goes to the same disk as file data.
The host sees disk offsets and lengths.
Only the host needs to know which sealed extents hold those bytes.

## Where a host begins and ends

In production a host is one pod of a Kubernetes Deployment: `sandbox-host`, the VM manager, which starts the VM processes; `cladefsd`; and the disk they share.
They start and end together.
Rollouts, scale-downs and node drains replace hosts all the time, and a replacement has an empty disk, a new address and no memory of the host before it.
A separate control plane outlives them all, sets how many there are and decides which VM runs where.

The design follows from that:

- **No host is waited for.**
  The bucket's records say who may write a cell, and any host can take it from there with a greater fencing token.
- **The host's disk is a staging area and a cache.**
  Only the daemon that wrote it can make sense of it, as a cell's state is in that daemon's memory alone.
  What must survive the daemon goes to a backup peer (Wal) or the bucket.
- **A host ends by moving its VMs, not by stopping them.**
  Host migration is the ordinary path, and `cladefsd`'s drain only cleans up after it.
- **What must be remembered across hosts is the control plane's:** fencing tokens, hand-over plans, and which hosts are gone.

So a `cladefsd` that starts again is a new host, in the same pod, on the same node or on a **fixed host** that keeps its disk.
It uses the part cache it finds there, and deletes the rest.
See [Production: a host is a pod](operating.md#production-a-host-is-a-pod).

## Following a disk write

1. **Access the window.**
   A disk byte has the same offset in the DAX window.
   The block driver copies ordinary block I/O to and from that memory.
   With filesystem DAX, the filesystem can access it directly.
   A read can share cached extent pages across forks or read zeros from a hole.
   A write makes the affected memory private to this VM.
2. **Track changes.**
   The driver marks pages dirty for block writes and through the kernel's DAX flush hook.
   Discard sends `UNMAP` for the whole mapping units covered.
   The daemon holds a bounded number of uncommitted discards; at the limit the driver commits and sends the discard again.
   Discarded blocks read as zeros.
   A store to the window alone carries no persistence guarantee.
3. **Flush.**
   The driver coalesces flushers, holds off block copies while collecting dirty runs, and sends `COMMIT` with `VIRTIO_EXTENT_COMMIT_DIRTY`.
   Runs describe changed pages, so the guest sends neither file contents nor a filesystem root in this request.
   A large set can span requests.
   Concurrent direct DAX stores do not inherit the driver's block-copy exclusion.
4. **Commit the image.**
   The daemon captures the changes and applies them and pending discards to the disk's `BlockDevice`.
   Its flush commits the block mapping's new root through the open cell.
   The daemon can group writes and reclaim clean private pages separately.
   The point at which it replies depends on the cell's fsync policy.

## DAX on Linux

Firecracker attaches the extent store device over virtio-PCI.
A **separate, same-ID** backend-served virtio-pmem device supplies the disk window (`F_PMEM_WINDOW`).
The `Mappings` memory backend describes the region to the daemon.
Firecracker rejects the extent device's legacy `dax_window_size` setting.
The image must fit the window, which also bounds online growth.

The daemon uses the VM's userfaultfd to serve missing pages and maps clean data from shared memory into the VM process.
KVM follows those mappings.
Private pages count against the VM process's cgroup.
The daemon can retain clean private pages after a commit and reclaim them under pressure.
See [limits and sizing](operating.md#limits-and-sizing).

Each device has a vsock stream to the daemon.
If the guest negotiates `F_COMMIT_VQ`, Firecracker connects queue 0 directly to the daemon's memory backend for dirty commits.
The driver uses the stream when that queue is absent or the request is too large for it.
Other requests, including `INFO` and `UNMAP`, still use the stream.

## DAX on macOS

On Apple Silicon, libmachine uses Hypervisor.framework (HVF).
The extent device supplies its own shared memory region (`F_DAX` with `F_DISK`), sized by `dax_window_size`.
The VMM handles guest faults through the HVF second stage.
On a stream commit the daemon asks the VM process for dirty data, applies it to the image and flushes the block device.
This path uses neither Linux userfaultfd nor Firecracker's pmem device.
Both hosts run a Linux guest.

## What a flush guarantees

For bucket-backed cells, `CreateCell` and `ForkCell` select an fsync policy.
Guest disk flushes request ordering.
They do not request upload, even when issued during guest `sync` or unmount.

- **Ordered** is the default.
  On Linux the daemon can reply once it has copied the dirty bytes into its ordered queue, before the block device flushes.
  A daemon crash, or the loss of the host, loses all those not uploaded.
  Background work writes them to the cell's files and uploads them.
- **Wal** replicates commits to a remote backup peer (`Peer WAL`) and records that peer in the bucket's taking record while uploads lag.
  A replacement host, or the same host's next daemon, fences and reads the tail from the backup peer before clearing it.
  Upload proceeds in the background.

**Uploaded** means the bucket acknowledged the commit.
To move a version to another host, make the version and wait for `SyncCell` on its source cell.
This covers cell commits as of the call.
It cannot flush a guest's outstanding writes.
See [durability and WAL recovery](operating.md#durability-and-peer-wal).

## The extent daemon

`cladefsd` owns the open cells, extent cache and shared memory arenas.
Firecracker runs one VM per process.
On macOS a process can host several VMs, and machined can embed the daemon or connect to an external one.
An embedded daemon shares the process's trust boundary.

**A VM must use the exact extent daemon instance it started with for its entire lifetime.**
Its memory mappings and open cells belong to that instance.
If the daemon exits, the VM exits too.
Even a replacement running the same build cannot take over a running VM.
See [why an upgrade requires a drain](operating.md#why-a-drain).

- **Control API.**
  The VM manager uses the [gRPC API](../crates/cladefs_proto/proto/cladefs/cladefsd/v1/cladefsd.proto) on `[daemon].control_socket`.
  It grants tenants, creates and places cells and manages versions.
  The daemon places cells under `[[disks]]`.
  Clients identify cells by tenant and cell ID.
- **VM access.**
  Keep the control socket and default VM socket out of jails.
  Bind-mount the socket returned by `Grant` into that tenant's jails.
  It scopes opens to the tenant.
  The tenant's arena holds its cached data and the default arena can share public bases.
  Each arena uses a memfd on Linux or an unlinked temporary file on macOS.
- **Linux process lifetime.**
  The daemon uses `SO_PEERPIDFD` (Linux 6.5+) to identify the connected process and must be able to kill a stalled peer before recycling memory it may still map.
  The startup doctor warns below 55,296 open files (1,024 plus 212 for each of 256 cells).
  See [host prerequisites](operating.md#host-prerequisites-and-cladefsd---doctor).
- **Host access.**
  Linux can expose the live image through a [FUSE disk file](operating.md#host-and-remote-storage-interfaces) at `MOUNTPOINT/TENANT/CELL/volume.img` beside `cell.json`.
  Its open takes the cell's writer slot, excluding a VM writer.

## Ephemeral cells

An ephemeral cell keeps its changes on one host.
It can inherit a bucket version, held by its `<child>head` record (`ephemeral_owner`) and one permanent `<parent>refs/<at>/<child>` reference, or start without a parent.
Its closed segments stay on the host and it has no uploader or versions of its own.
It belongs to one VM: it moves with that VM, and once the VM has ended it can only be deleted.
Its record names the daemon that has it by that daemon's [boot ID](glossary.md), its incarnation, which each start makes anew.
So it ends with its daemon, a crash and restart on the same disk included, unless handed over first.
`DecommissionHost` writes a tombstone for a lost incarnation so the collector can abandon its cells.

For a live hand-over, the target copies segments while the guest runs.
Then the source offers the cell, the target gets the rest of its files and its index, and moves the cell with one conditional write of its record, which names the host and the one copy (`<CELL>.<COPY>`) that is the cell.
The [hand-over model](../crates/spec_models/src/handover.rs) checks this against daemons that crash or drain, writes that land late, aborts and decommissioned hosts, and the [VM move model](../crates/spec_models/src/vm_move.rs) what a manager does with several cells when a move stops part way.
See [ephemeral migration](operating.md#peer-live-migration-of-ephemeral-cells) and [bucket-backed migration](operating.md#live-migration-of-bucket-backed-cells).
