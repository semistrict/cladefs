# Asking the cgroup over the daemon and its VMs for all of the cold memory

**Tried:** 2026-12-24 and 2026-12-25, board 14532, commits `f3530f8f2` to `a5db93c50` of the pull request that brought shared reclaim.
**Idea:** The kernel compares ages within what one request covers, so one request to the lowest cgroup over the daemon and every VM takes the coldest memory of them all (`reclaim-of-one-side.md`), and nothing else is needed.
**Result:** What it takes is the coldest, and it takes it too slowly on a host full of VMs.
VMs held by a 12 GiB host with 12 GB of zram, each started until four in a row were refused 10 s apart (`cells-per-host`, `CLADEFS_CELLS_FILL=1`):

| Reclaim | VMs held |
|---|---|
| of each VM's cgroup, as in `main` | 113, 121, 120, 120 |
| of all, asking for less as memory comes back | 85, 82 |
| of all, in requests of 64 MiB | 95 |
| of all, one large request a pass | 80, 86 |
| of all, four requests at once | 88 |
| of all while most of what it gives is the daemon's, else of each VM | 103, 102 |

One request for 395 MiB took 10.7 s with 80 VMs, 8.6 s of it on the CPU.
Measured again on 2026-12-25, once evictions of idle cache spared what VMs map (board 19890), the 64 MiB form held 97 and 97, beside `main`'s 123 and 135, and moved some 90 MiB/s to zram and back once the host was full.
The last row's rule also failed the `shared-reclaim` case twice: once the cache gave less than the VMs, the rest of it, cold, was left alone for up to 32 s, and gave 60 MiB of 96 in 120 s.
**Why it's dead:** The kernel serves a request in some twenty batches, each walking every cgroup below the one asked, and ages the memory of each as it goes: the time goes by the number of VMs, not by the bytes.
A host that fills is refused VMs while the kernel still looks for cold memory it has.
Nor may anything wait for such a request: a small one first and the VMs asked after it held 148 VMs beside `main`'s 138 on a quiet host, but 97 beside 134 once other work took 40 to 50% of the host's CPU, as a request for 16 MiB then took up to 28 s.
**What is done instead:** a small request to all says where the coldest memory is, and meanwhile each VM is asked for its portion of the rest by what the last one said (`governor::reclaim`).
With the work held to 12 of 48 CPUs, that held 123 VMs, the small request first 112, and `main` 111.
In six pairs of fills, each two begun at the same moment in two equal VMs of one host, it held 149, 147, 144, 90, 105 and 146 VMs beside `main`'s 141, 155, 119, 89, 138 and 144: as many, within the noise (`profiles/runs/2026-12-25-vms-per-host-shared-reclaim.json`).
Once the host was full it moved some 10 MiB/s to zram and back, `main` some 1.
**Reopen if:** The kernel serves `memory.reclaim` of a cgroup with a hundred children as fast as that of one, such as by keeping the generations of all in one order.
