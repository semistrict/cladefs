# Moving several cells by one hand-over, all or none

**Tried:** 2026-11 to 2026-12-27, in `main` until this file's commit; `bucket_cell::head::handover` had `prepare`, `publish` and `recover`, a plan up to 64 cells.
**Idea:** a VM's disk, memory and SQLite cells move together or not at all, so that no VM is left with a cell on each host: each cell reserved in the order of their IDs, one decision for all written on the first, then every reservation settled.
**Result:** it worked, but a cell was given away in several writes: the decision on the first, then each cell's own, with the installs in between.
Every crash between two of them needed a recovery of its own, for each kind of cell, and those had most of the hand-over's bugs: one accepted by a target whose disk was then lost was held by nobody for good, a restarted target could finish the ephemeral cells alone, an abort asked again took a cell that had moved back.
**Why it's dead:** the bucket writes one record at a time, so "all or none" is a protocol of its own, while the VM manager needs no such thing: it starts the VM on the target only once every cell has arrived, and moves those that did back if one can't.
A hand-over of one cell is decided and given away in one write, for both kinds, and a VM's cells move at the same time.
**Reopen if:** a VM must run on the target before all its cells are there, or the store can write several objects in one conditional transaction.
