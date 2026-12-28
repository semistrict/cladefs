# Promoting an ephemeral cell into a persistent one in place, under the same ID

**Tried:** 2026-11-27 to 2026-12-26, board 14975 (`PrepareEphemeralPromotion`, `PromoteEphemeralCell`, `AbortEphemeralPromotion`); deleted by board 20226, the user's decision.
Pull request #392, its last round of fixes (boards 19664, 19656, 19663), was closed unmerged.
**Idea:** A VM starts on cells that never touch the bucket, and only the few worth keeping, or moving through the bucket, are uploaded: under the same ID and keys, and for memory with the VM running on.
**Result:** It worked, but every place that asks whose a cell is had to answer for a third kind, neither ephemeral nor persistent.
A promotion wrote the bucket's record, its state, a marker in the cell's directory and the open cell in turn, and a crash or another call could come between any two of them.
Its bugs kept to that pattern: a lost host's promotion that nobody could finish (19664), promotions and hand-overs of one cell at once (19656, 19663), and more open when it went (19836, 19743, 19657, 20044, 20060).
Deleting it took out about 1,900 lines of `cladefsd` alone, and a field of every head read.
**Why it's dead:** Nothing needs a cell to change its kind.
A VM moves by the hand-over of its ephemeral cells between hosts, with nothing uploaded and one write of each cell's record; and data to keep is written to a persistent cell, such as a persistent fork of the same parent version, by whoever wants it kept.
A cell is therefore ephemeral or persistent for good, which every reader may rely on.
**Reopen if:** An ephemeral cell must become persistent, too large to copy, on a host with no peer to hand it to; and then with one conditional write that changes its kind once all its data is in the bucket, with no state in between.
