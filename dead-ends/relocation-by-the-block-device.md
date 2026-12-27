# Relocation by the block device over a cell, instead of by the cell

**Tried:** 2026-12-26 to 2026-12-28, board 20034.
First in flushes of its own (PR 442, closed; branch `t3/explain-compaction`), then in the block device's ordinary flushes (branch `t3/compaction-by-sparse-list`, commit `92929ea15b`, never a PR).
**Idea:** two layers compact, neither knowing what the other does: the cell copies whole extents out of its sparse segments, though most of their blocks may be dead, and the block device writes its own sparse extents again.
Only the block device knows which blocks are live, so it alone should copy: the cell names the extents of its sparse segments, the block device writes their live blocks elsewhere, and frees them.
**Result:** both worked in tests, and neither was worth landing.

- *Flushes of its own:* about 180 lines of the cell's copying went, and 960 of production code came: reads outside the device's lock, retries when a commit changed the tree meanwhile, a budget, and a relocator started, stopped and drained with each disk.
- *Ordinary flushes*, each taking up to 1 MiB of what the cell lists: 105 lines of production code fewer than `main`.
  Measured against `main` over 3,000 commits to a 16 MiB image, four rounds alternating on isolated CPUs (`profiles/runs/2026-12-28-relocation-by-cell.json` and `2026-12-28-relocation-by-block-device.json`):
  - Small commits, each uploaded: the bucket held 68.5 MiB on average, not 109.9, with 245 MiB written, not 447.
  - Hot and cold commits apart: 77.2 MiB, against 75.8 in three of `main`'s rounds and 83.0 in the fourth.
  - A guest's ordinary `fsync` took as long as before, but the slowest hundredth of commits reached the cell 21 to 22% later (8.3 to 10.1 ms, 10.0 to 12.3 ms), which an `fsync` of a stronger level waits for.
    Taking 512 or 256 KiB a flush still left them 10 to 15% later, and held more.
  - A disk written lightly after heavy writes stopped compacting: in the simulator, 16 seeds of a page a commit, `main` went on relocating 1 to 2 MiB every 64 commits, and the other almost nothing, holding up to a tenth more after 6 such rounds.

**Why it's dead:** only a flush that writes the tree can empty an extent, and that ties compaction to the guest's commits.
Small commits go to the delta journal, so a disk written lightly has almost no such flush, and one that has them makes a commit wait for the emptying.
Flushing apart from the guest's commits avoids both, and is a second writer of the tree: a subsystem larger than the copying it replaces.
**Reopen if:** the tree comes to be written beside the guest's commits for another reason, so that emptying extents there is nearly free; or the bytes kept and written for disks of small, often uploaded commits come to matter more than the slowest commits' latency.
