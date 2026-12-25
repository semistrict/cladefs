# Asking the kernel for the cold memory of the daemon or of its VMs, each apart

**Tried:** 2026-12-24, board 14532.
Reclaim asked of each VM's cgroup was in `main` until then (`spawn_vm_reclaim`), with `MemoryLow=` on the daemon's unit; the rest was tried in an experiment only, whose script and tables are on the task.
**Idea:** A host short of memory should lose what is cold, of the extent cache and of its VMs' RAM.
Reclaim by VM lets each VM's own memory pressure say how much it can spare, and `memory.low` keeps the daemon's cache from paying for its VMs.
**Result:** Four KVM guests of 192 MiB beside a cache of 512 MiB they mapped, Linux 6.18.62, MGLRU, zstd zram.
The share of what the kernel took that was cold, in percent:

| Reclaim asked of | Hot cache, cold VMs | Cold cache, hot VMs | Half of each | Scattered |
|---|---|---|---|---|
| each VM's cgroup | 100 | 0 | 61 | 62 |
| the daemon's cgroup | 0 | 100 | 49 | 85 |
| the daemon's cgroup, by `memory.max` | 0 | 100 | 24 | 85 |
| the cgroup over both, `memory.low` on the daemon as large as its cache | 100 | 0 | 97 | 90 |
| **the cgroup over both** | 100 | 100 | 99.9 | 100 |
| the root cgroup | 100 | 99 | 99.9 | 100 |
| none: the kernel's own, short of memory | 100 | 97 | 99.8 | 99.8 |

With `memory.max` on the daemon and the cache hot, a guest's pass over it went from 5.5 ms to 42 s.
A `vm.watermark_scale_factor` of 1000, for `kswapd` to do it all, took cold memory alone too (99.9 to 100), but keeps 10 to 20% of the host free, and has no brake for a VM that stalls.
On a hotbed host, 62% of the pages by-VM reclaim had swapped out had come back, against 7.7% of the cache's.
**Why it's dead:** Only the kernel sees both used, and it compares ages only within what one request covers.
Asked of one cgroup, it takes that one's youngest page before another's oldest, and it doesn't count uses by processes outside the cgroup: VMs use the cache's pages, which are charged to the daemon.
A limit or a protection on the daemon's cgroup is the same split, made by the operator.
Asked of the VMs alone it is still of use, and is done, once a request to the cgroup over both has said which of them have the coldest memory: that request alone is too slow on a full host (`shared-reclaim-in-requests-to-all-alone.md`).
**Reopen if:** The cache's pages are charged to the VMs that use them, or the daemon can tell itself which of its pages VMs use, at less cost than the kernel does.
