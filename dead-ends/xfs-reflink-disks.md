# Disks formatted as XFS with reflinks, mounted with DAX

**Tried:** until 2026-12-26, the disks' default filesystem (`cladefsctl import --fs xfs`, the unkernel guests, most guest tests); no longer made since the switch to ext4, their patches and tests deleted.
Disks made before still open, with a warning (the user, 2026-12-28).
**Idea:** XFS scales well, grows online, and copies a file inside a guest by sharing its extents (`FICLONE`), which costs no space.
**Result:** Linux 6.18's DAX code was not right for shared extents.
It took six patches of our own for it (a share count left on freed folios, 2 MiB entries under a 4 KiB copy-on-write fault, failed faults not rolled back, read faults taking each other's mappings away, folios disassociated while still referenced, page faults racing a copy-on-write `write(2)`), found one after another by losing or corrupting data in tests, and none of them was upstream.
Two more were for XFS's log recovery and an assertion.
A guest gains little from sharing extents, as cladefs shares them between cells beneath any filesystem.
**Why it's dead:** the cost was in keeping reflinks and DAX right together, forever, for a feature the layer below already has.
ext4 needs none of the eight patches, and two small ones of its own (guest/linux/patches' 0028 and 0029); laid out with its metadata together (`crates/ext4_layout`), it scatters less of it over a disk.
**Reopen if:** upstream's DAX handles shared extents without patches (the series 0018 to 0023 or its like merged, xfstests' `clone` and `dax` groups clean under KASAN), and a workload needs file copies inside a guest to share space.
