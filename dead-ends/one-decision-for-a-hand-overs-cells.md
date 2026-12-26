# One decision in the bucket for all the cells of a hand-over

**Tried:** to 2026-12-24, bucket layouts up to 45; `head::handover` and `layout::transfer` at `d453219c9`; audited in Specular run `20261222-141505-7f34` (board 19669).
**Idea:** a VM's cells move together or not at all.
The first cell's record reserved the group and carried its decision, the others' records pointed at it, and the target staged each cell in a directory beside its place and renamed it there once the group was accepted.
**Result:** the audit reproduced 44 bugs, 33 of them in these steps: a crash between the decision, the renames, the removal of old copies and the settling of each record left cells reserved for good, old copies installed over accepted ones, or the last copy deleted.
Each step needed a recovery of its own, at boot, in the reaper and in every retry, and each recovery raced the others.
**Why it's dead:** who has a cell was said in several places (its record, the first member's record, the directory's name, marker files), and a hand-over had to change them all.
No ordering of the steps leaves every crash with one answer.
It now has one: the cell's record names the host and the one directory (`<CELL>.<COPY>`) that is the cell, and one conditional write moves it.
The price is that a VM's cells may move in part, which the VM manager puts right (`docs/operating.md`, "When only some cells of a VM moved"; the user agreed, 2026-12-24).
**Reopen if:** buckets get a conditional write over several objects at once.
Then one such write could move all the cells, still with no decision, reservation or rename beside it.
