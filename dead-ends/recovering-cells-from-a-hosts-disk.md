# Recovering a host's cells from its disk

**Tried:** until 2027-01-02: cell directories with a commit log (`local_cell`'s `wal.rs` and `cell/opening.rs`), synced for the level Local, and read back whenever a cell was opened, above all by a daemon started again on the same disk.
Pull request #535, its last round of fixes, was closed unmerged.
**Idea:** A commit synced to the host's disk outlives a crash of the daemon and a power cut, so a restarted daemon goes on with its cells, commits that the bucket lacks included.
**Result:** It held most of `local_cell`'s hard code and bugs.
The nightly fuzzer's finding of 2026-12-31 led to nine separate ways in which a power cut left files that recovery misread, among them stale frames, torn headers and a log older than its segments; each fix had to reason about what every earlier write might have left.
Each opening of a cell ran it, even by the daemon that had closed the cell moments before and had known everything in it.
**Why it's dead:** Nothing needs it.
A production host is a pod that never comes back, a commit that must outlive its host is Wal or Uploaded, and Ordered promises nothing past the daemon.
A cell's state is therefore in its daemon's memory alone, and its files are room for data that this memory points to: a cell stays open until the bucket has all of it, a VM that comes back attaches to it as it is, a hand-over sends the index from memory, and a new daemon deletes what the last one left.
**Reopen if:** A level between Ordered and Wal must outlive a crash of the daemon on the same host, for VMs that can wait for that host to come back.
Then look first at handing the cells' memory from one daemon process to the next, which reads no state from files either.
