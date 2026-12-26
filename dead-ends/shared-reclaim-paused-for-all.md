# Asking for less cold memory, or pausing, as what was taken comes back

**Tried:** 2026-12-24 and 2026-12-25, board 14532, not in any commit but the first form (`f3530f8f2` to `a5db93c50`).
**Idea:** The kernel meets a request with memory in use once none is colder, and that comes back within microseconds without showing in a VM's memory pressure.
If much of what a pass took is back by the next, there is nothing cold left: ask for less, or wait, twice as long each time.
**Result:** On a full host some VM always has memory back, so the pass of all was held up by the few that were busy.
With 6 GB of zram, a host held 84 and 86 VMs with an exponential pause, 94 and 98 with no rule at all, and 91 to 100 with `main`'s reclaim by VM; with 12 GB, 85 and 82 asking for less, and 95 with no rule.
Without any rule, a full host swapped 31 MiB/s in and out for as long as it was full.
Telling what came back by the refault counters of `memory.stat` misjudged it too: they lag by several MiB on 48 CPUs.
**Why it's dead:** One verdict for the whole host mixes VMs that are idle with VMs that are busy, and the busy ones are heard.
**What is done instead:** each VM, and the daemon, is judged by its own `memory.swap.current`, and put off alone (`governor::reclaim::Given`).
**Reopen if:** The kernel says of a request how old the youngest memory was that it took.
