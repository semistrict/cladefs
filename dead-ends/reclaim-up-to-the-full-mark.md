# Reclaiming just as much as ends a host's being full, or a share of its headroom more

**Tried:** 2026-12-25, board 14532; the first was in `main` until then (`vm_reclaim_watermark`).
**Idea:** A host found full takes VMs again once it has a certain amount of memory available (`governor::full_until`), so reclaim need bring it there and no further.
When that proved too little, an eighth of `[memory].headroom` more, so that the margin goes by the host's size.
**Result:** Up to the mark alone, passes ended 4 to 30 MiB short of it, second after second, with VMs refused all the while.
A 12 GiB host held 92 and 103 VMs so, where `main` held 115 in the same run: `main` ended there too, but took 4 MiB at least of each VM, and so mostly went past it.
An eighth of the headroom more, 128 MiB on that host, brought it to 136 and 126, with `main` at 133.
But the `shared-reclaim` case, with a headroom of some 8 GiB, failed twice: 1 GiB past the mark is more than the host had cold, so 53 MiB of cache was evicted in one run, and in the other the VM stalled, for which nothing more was asked, the cold cache included.
**Why it's dead:** The mark is a threshold others wait for, and what aims at a threshold hovers under it.
And what is cold doesn't go by the headroom, so a margin that does takes memory in use on a large host.
**What is done instead:** a fixed 128 MiB past the mark (`governor::reclaim::PAST`).
**Reopen if:** A host's being full no longer ends at a fixed amount of available memory.
