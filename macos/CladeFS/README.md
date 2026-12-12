# CladeFS for macOS (Standalone FSKit + In-Process V8 Unkernel)

Standalone macOS `.app` bundling an FSKit `UnaryFileSystemExtension` (`CladeFSExtension.appex`)
that mounts Linux disk images (`ext4`, `xfs`, `erofs`, `btrfs`, `vfat`, `exfat`, `squashfs`) and
`cladefs` `Kind::Disk` cells directly via in-process V8 `unkernel` + `cladefs-lisafsd` (PID 1).

## Architecture

- **`crates/cladefs_fskit`**: Rust engine + C FFI (`libcladefs_fskit.dylib`)
  - Exposes local disk images (`FileBacking`), FSKit `FSBlockDeviceResource` callbacks
    (`CallbackBacking`), or `cladefs` `Kind::Disk` cells (`CladefsCellBacking`) to Linux 7.3
    `unkernel.wasm` as `/dev/wda` (`kwblk`, 512-byte sectors) without requiring custom DAX patches.
  - Synthesizes a minimal PID-1 `newc` CPIO initramfs containing `cladefs-lisafsd --init-dev /dev/wda`,
    caches V8's compiled Wasm module (`unkernel.wasm.v8cache`) for ~80 ms warm boots, and cleanly
    unmounts via `MID_INTERNAL_SHUTDOWN`.
  - Translates Linux wire flags/errnos and maps macOS xattrs into Linux's `user.*` namespace.
- **`macos/CladeFS`**: SwiftUI host app + FSKit `.appex`
  - Bundles `unkernel.wasm` and static aarch64 `cladefs-lisafsd` inside `CladeFSExtension.appex/Contents/Resources/`
    and runs V8 `MAP_JIT` directly inside the sandboxed FSKit extension process.
  - Declares `FSShortName = cladefs`, `FSSupportsPathURLs`, and `FSSupportsGenericURLs` (`cladefs://`).

## Building

```bash
./macos/CladeFS/scripts/build-app.sh
# Or build a Developer ID signed + Apple notarized DMG/zip distribution:
./macos/CladeFS/scripts/release-macos.py --team D9G32AG3E5 --notary-profile pablo-notary
# Or point at a locally built kernel (e.g. from //gpl:unkernel-vmlinux-dax):
UNKERNEL_WASM=/path/to/unkernel.wasm ./macos/CladeFS/scripts/build-app.sh
```

> **Note on FSKit signing:** If `xcodebuild` reports a missing provisioning profile for
> `com.semistrict.cladefs.filesystem` (`com.apple.developer.fskit.fsmodule`), open
> `macos/CladeFS/CladeFS.xcodeproj` once in Xcode with your Apple Developer account signed in so
> Xcode generates the `com.semistrict.cladefs.filesystem` provisioning profile.

## Usage

1. Launch `macos/CladeFS/build/CladeFS.app` (or copy it to `/Applications` and launch once).
2. Enable **CladeFS File System** in **System Settings → General → Login Items & Extensions → File System Extensions**.
3. Mount a Linux disk image or a hotbed/cladefs bucket cell directly from Terminal:
   ```bash
   mkdir -p /tmp/mnt

   # Raw Linux disk image (ext4 / xfs / erofs / vfat / exfat / squashfs) — no hdiutil needed:
   mount -F -t cladefs /path/to/disk.ext4 /tmp/mnt

   # Immutable bucket-backed hotbed cell version (read-only):
   mount -F -t cladefs -o ro,cell=0/<base32_cell_id>/<version> ~/.hotbed/machined/cladefs /tmp/mnt
   # (or prefix raw decimal tenant/cell IDs with `dec:`, e.g. `cell=0/dec:309055293751347/<version>`)

   # Clean unmount:
   umount /tmp/mnt
   ```

## Linux Filesystems: Mounting vs. Embedded Seed + Online Kernel Resize

`unkernel.wasm` (`v0.3.0-261211-8c60aa6`) compiles in writable `xfs`, `ext4`, `vfat`, and `exfat`
plus read-only `erofs`, `squashfs`, and `iso9660`. For creating new Linux cells on macOS without
bundling `mkfs.*` tools, `crates/cladefs_fskit` writes a tiny RLE-encoded seed image, stamps a
fresh RFC 4122 v4 UUID + checksum, and boots `unkernel` once with `cladefs-lisafsd --grow` to
expand it online via the Linux kernel's resize ioctl:

| Filesystem | In `unkernel.wasm` | Mount RW/RO | Online Kernel Grow Ioctl | Embedded Seed + Grow Status |
|---|---|---|---|---|
| **XFS v5** | Yes | RW / RO | `XFS_IOC_FSGROWFSDATA` (`0x4010586e`) | **Implemented** (`xfs_seed.bin`, 11,204 B for 300 MiB min; `META_UUID` + 4 AG SB + log header UUID stamp) |
| **ext4** | Yes | RW / RO | `EXT4_IOC_RESIZE_FS` (`0x40086610`) | **Implemented** (`ext4_seed.bin`, 8,036 B for 32 MiB min; `meta_bg,^resize_inode,metadata_csum_seed` + primary SB raw CRC32C) |
| **btrfs** | No (`CONFIG_BTRFS_FS` off) | — | `BTRFS_IOC_RESIZE` (`0x50009403`, `"max"`) | **`--grow` wired** in `cladefs-lisafsd`; seed trick works via `BTRFS_FEATURE_INCOMPAT_METADATA_UUID` once enabled in `unkernel.wasm` |
| **vfat / exfat** | Yes | RW / RO | None in Linux kernel | Mounts existing images RW; no POSIX perms/symlinks/hardlinks/xattrs/journal, so unsuitable for CladeFS Linux cells (trivial ~150-line pure-Rust formatter if ever needed for removable media) |
| **f2fs** | No | — | None (offline `resize.f2fs` only) | Cannot use template + online kernel resize |
| **nilfs2 / bcachefs** | No | — | `NILFS_IOCTL_RESIZE` / `BCH_IOCTL_DISK_RESIZE` | Kernel ioctls exist, but filesystems are not compiled into `unkernel.wasm` |
| **erofs / squashfs / iso9660** | Yes | RO only | None (immutable by design) | Supported for read-only image mounts |
