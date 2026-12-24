# virtio_extent

cladefs's virtio extent-store device (doc-4, device type `0x4658`) but its virtio transport: one copy of it, which every VMM hosting the device serves, so that its protocol, which is versioned and never migrates, can't drift between them.
Its VMMs are cladefs's Firecracker fork (`vendor/firecracker`, `src/vmm/src/devices/virtio/extent`, the reference adapter) and libmachine (`crates/libmachine`, `src/devices/virtio/extent.rs`).

The protocol itself (`protocol`) is `cladefs::extent_requests`'s, re-exported, as the extent daemon answers it.
The crate's documentation lists the modules.

Nothing in its public API is one VMM's, and it depends on no VMM's crates, nor on vm-memory.

## What a VMM's adapter does

Its transport:

- Offers the device as a virtio-PCI device of type `0x4658` (MMIO can't describe a window of the device's own), with the features `VIRTIO_F_VERSION_1` and `Device::features`.
  Every request travels over the device's vsock stream, which the extent daemon answers, so the device has no request queue.
  A driver must take every feature offered: `check_acked` refuses its activation otherwise.
- May offer one queue, the commit queue (`VIRTIO_EXTENT_F_COMMIT_VQ`), for a writable disk whose window its memory backend serves.
  It hands the queue to the extent daemon through that backend, and must stop it before a snapshot and before `Device::release_cell`.
  Firecracker does; libmachine offers no queue.
- Reads the configuration space with `Device::read_config`; ignores the driver's writes to it.
- As the driver activates the device: checks the features and calls `Device::activate` with a `ConfigInterrupt` that raises the transport's configuration change interrupt, by which the driver hears of a new capacity and of asks for its stats.
- On a reset: calls `Device::reset`.
- Sets `cladefs::thread`'s spawner, which starts the daemon's client threads and those serving the window's faults, if they are to run confined (Firecracker's start under its VMM thread's seccomp filter); and does the activation and the reset on such a thread, not a vCPU's.

The DAX window, by implementing `WindowVm`, in one of two ways:

- **As a virtio-pmem device's memory** (Firecracker): `WindowVm::pmem_window` says where the VMM placed it.
  The extent daemon serves its faults through the VMM's memory backend, and the adapter maps nothing.
  Firecracker refuses a window of the device's own (`dax_window_size`).
- **As a window of the device's own** (libmachine): `WindowVm::reserve` reserves its guest physical range, a 64-bit BAR sized and aligned as BARs are, at a given address on a restore.
  The adapter describes it to the driver as the shared memory region `Device::shm_region` with `VIRTIO_PCI_CAP_SHARED_MEMORY_CFG` capabilities on that BAR.
  On macOS it maps and unmaps pages as cladefs's stage says (`WindowVm::map`, `unmap`), and hands the guest's faults on the window to `window_fault`.
  It gives the device a `PrefaultGuestMemory` if it can (`Device::set_prefault`).

Its connection to the extent daemon: `Device::new` connects to the socket its configuration names; `Device::connected` takes a connection the VMM made, as libmachine does to the daemon in its own process.

It stops the VM:

- when the extent daemon goes (`OnLost`): Firecracker exits with status 158, libmachine's machine ends with `Error::ExtentDaemonLost`;
- when a guest's access to a window of the device's own is refused for good, a page nothing maps there or a write past `private_max`: libmachine's machine ends with `Error::AccessRefused`.

Snapshots, with the VM paused:

- To snapshot: `Device::take_snapshot_with`, then saves `VIRTIO_EXTENT_VERSION`, its transport's state and `Device::state` in its own format.
  `SnapshotMode::Versioned` makes a version of the cell, which restores fork from; without `F_DISK` the guest's filesystem must be frozen first.
  `SnapshotMode::Migration` makes none, for a cell handed over whole.
- If the VM's snapshot fails after that: `Device::drop_snapshot`, or the cell keeps a version no snapshot names, and all it holds, for good.
- To restore: refuses a snapshot whose version `check_version` refuses, restores its transport's state, and makes the device with `Device::restore` (or `restore_connected`), whose window is where the snapshot had it.
- To hand its cell over and keep the VM: `Device::release_cell`, then `Device::reopen_cell` if the hand-over is abandoned.
  The VM must not run between the two.

The device's state in a snapshot (`persist::State`) is a frozen format, "snapshot extent state" (doc-28).

## Tests

```sh
bazel test //crates/virtio_extent:virtio_extent_test        # protocol, configuration, notices
bazel test //crates/virtio_extent:virtio_extent_loom_test   # docs/memory-ordering.md
bazel test //crates/virtio_extent:virtio_extent_fuzz_test
```

The device against a real extent daemon is tested through its VMMs, with their guests.
