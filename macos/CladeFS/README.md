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

## Checking menu bar windows across Spaces

Repeat this check for **Settings…**, **Mount Image or Cell…** and, with the service running,
**New Cell…**. Leave the forms unsaved.

1. Open the window from the status menu on a desktop. Enter a recognizable value in a text field.
2. Take another app full screen. Reveal the menu bar and choose the same CladeFS command.
3. After the Space transition settles, check that the same form is in front, the value remains,
   and the full-screen app is still visible behind it. Checking only the window title misses
   a window left on a different desktop.
4. Click the other app to check that the form can go behind it. Reopen the form from the menu,
   close it with the red close button, then reopen it again and check that the draft is gone.
