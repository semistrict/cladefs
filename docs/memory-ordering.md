# Memory orderings of the host crates' atomics

For whoever changes an atomic in `crates/cladefs_core`, `cladefs_wire`, `cladefsd`, `local_cell`, `bucket_cell` or `virtio_extent`: which orderings carry an argument, which access pairs with which, why that is enough, and which loom model shows it.
A change to one of these orderings, or a new atomic that orders anything but itself, belongs here, with a model if it carries an argument.

Shuttle, which runs this repo's concurrency tests, treats every atomic as `SeqCst`, so no Shuttle test can see an `Acquire`, `Release` or `Relaxed` bug.
loom can: its model lets a load read any store that happens-before doesn't hide from it.
A model's verdict counts, not an audit's.

## How it is checked

- **Models.**
  The protocols modelled are small types the production code uses, built on a `sync` module that is std's, or loom's with the crate's `loom` feature: `cladefs_core::sync` (atomics and a `OnceLock` with std's orderings) and `virtio_extent::sync`.
  The models are `loom` test modules beside them:

  ```sh
  bazel test //crates/cladefs_core:cladefs_core_loom_test \
      //crates/virtio_extent:virtio_extent_loom_test
  ```

  `//:shuttle_loom_unit_tests` runs them too.
  None needs a preemption bound.
- **Ordering mutants.**
  `crates/*/loom-mutants/*.patch` each weakens one ordering (`Release` or `Acquire` to `Relaxed`) or puts a bug a model found back.
  `scripts/loom-mutants.sh` applies each, runs the model its header names and expects it to fail.
  A mutant marked `# Fate: equivalent` must pass instead: its site is stronger than needed.
  `scripts/test.sh`'s scripts part runs `--check`, which only applies and reverses each.
- **Classes**, after AtomVChecker: (1) an ordering too weak to publish the state related to it; (2) an `AtomicPtr` whose pointee isn't synchronised; (3) an ordering stronger than needed.
  These crates have no `AtomicPtr`.

An atomic that only counts, numbers or reports, read as a number, publishes nothing and isn't listed here.
Nor is a test's: a switch set before the threads it affects start, or a count read after they are joined.

## Protocols with an ordering argument (modelled)

| Atomic | Publishes | Pairing and argument | Model | Mutants |
|---|---|---|---|---|
| `cladefs_core::hearing::Occurrence::state`: the VM process's news that its daemon is lost (`Client::lost`) | its listener (`OnceLock`), to `happen` | `listen`: set the listener, then `fetch_or(LISTENING, Release)`. `happen`: `fetch_or(HAPPENED, Acquire)`. Two RMWs of one atomic: the later one sees the earlier one's bit and calls the listener, exactly once. If `happen` sees `LISTENING`, its Acquire reads from `listen`'s Release, so the listener's write happens before `get`. `happened()` is `Relaxed`: its readers come after a request failure, which `happen` precedes on the receiving thread. | `hearing::loom::occurrences_are_told_once` | `occurrence-happens-relaxed`, `occurrence-listens-relaxed`, `occurrence-told-by-a-store-and-a-load`: killed |
| `virtio_extent::notices::Resizing::{capacity, asked}` | in `answered`, the ask cleared, to a driver reading the capacity it took | `answered` (under `changing`): `asked.store(0)`, then `capacity.store(c, Release)`. `Resizing::known`, the driver's read (`Device::read_config`): `capacity.load(Acquire)`, then `asked`. A read of the taken capacity is ordered after the ask's clearing, so the guest never reads the capacity it took together with the ask it answered. Nothing orders `changed`'s pair of stores against a read in this way: a read may take the new capacity with the old ask. The configuration interrupt that `changed` raises afterwards has the driver read both again. | `notices::loom::capacities_taken_are_read_with_their_asks_answered` | `answers-release-no-capacity`, `capacities-read-relaxed`: killed. `answers-clear-asks-relaxed`, `asks-read-relaxed`: equivalent (class 3) |

`Occurrence` is one atomic, not a flag and a listener's, for a reason: with two, each side stores its own and then loads the other's (store buffering), and under anything weaker than `SeqCst` both may miss, so the listener is never told.
Under `SeqCst` both may see, and it is told twice.
The third mutant puts that back.

## Fences (not modelled)

Each of the first three is a store on each side, a `SeqCst` fence, then a load of what the other side stored, so that at least one side sees the other.
No loom model covers them.

| Sites | One side | The other |
|---|---|---|
| `cladefs_core`: `open_cell/opening.rs`, `read_only.rs`; `bucket.rs` (keys forgotten, or revoked by their KMS) | an opening registers its halt, fences, then checks whether the cell's keys are revoked or forgotten, and refuses | the keys are forgotten, a fence, then `halt_cells_on` halts the cells registered. No cell stays open whose keys went as it opened. |
| `local_cell::footprint::disk_full`; `bucket_cell::cache::shard`'s admissions | a write counts its pledge on the disk, fences, then reads what the part cache holds | the part cache counts the part, fences, then reads what the cells left (`HostDisk::spare`), and gives the room back if there isn't enough. Both can't take the last room. |
| `cladefsd`: `memory_backend/handler/commit_memory.rs` | `register_waiter` lists its bell, counts itself in `waiting`, fences; its caller then checks for room | memory is released, then `wake_waiters` fences and loads `waiting`. No waiter sleeps through a release. |
| `cladefsd`: `memory_backend/handler/vq_worker.rs`, the commit queue | the used element is written, a `Release` fence, then `used.idx` | `avail.idx` is read, an `Acquire` fence, then the ring and descriptors: virtio's order, with the guest's driver on the other side of each |

## Orderings stronger than needed (class 3)

Each of these publishes nothing beyond its own value, or is already ordered by a lock or a system call.
Weakening one to `Relaxed` is an equivalent mutant by the argument given.
A loom model would have to model the socket, eventfd or tokio `Notify` that carries the order.
They stay as they are: weakening them would trade a model-free argument for nothing measurable.

| Site | What orders it instead |
|---|---|
| `cladefs_wire::client::connection::Client::closing` (Release store in `close`, Acquire load as the receiving loop ends) | `close` stores, then shuts the socket down. The loop ends on the receive that the shutdown ends, a kernel ordering. A daemon going at the same instant is a race no ordering decides. |
| `cladefs_wire`'s `CellClient::copying` (Release in `create_dax_window_in_host_memory`, Acquire in `copies_on_write`) | only the bool |
| `cladefsd::server::Connection::closing` (Release once the connection ends, Acquire in `going`) | only the bool. `going` is a hint the writer path polls. |
| `cladefsd::server::vm_process::Peer::let_go` (swap AcqRel, loads Acquire) | swapped once, to shut the socket down once; read by `gone` after the connection ended. Only the bool. |
| `cladefsd::server::tenant::Counted` connections (fetch_add/sub AcqRel) | a limit counter: only itself |
| `cladefs_core::OpenCell::flush_turns` (fetch_add Release, load Acquire) | a count of turns, read as a number |
| `cladefs_core::dax::uffd::rules::Lift::asked` (fetch_add AcqRel, load Acquire) | the eventfd write that follows the ask, and the read that precedes the load, carry happens-before through the kernel, so the load sees the ask by coherence |
| `local_cell::durability::Helpers` (`update` AcqRel, fetch_sub AcqRel) | a semaphore count of helper threads: only itself |
| `bucket_cell::object_bucket`'s `honoured` (Release, Acquire) | only the bool: the bucket honours conditional writes. The probe runs under `probe_gate`. |
| `bucket_cell::host_disk::HostDisk::pressure` (swap AcqRel, load Acquire) | only the bool. Uploaders are told through `urged`'s lock. |
| `bucket_cell::trace::ENABLED` (Release store, Relaxed load) | the Release pairs with no Acquire. `TRACER` is a `OnceLock` with its own ordering, and a span that sees `enabled()` before `TRACER` is set makes none. |
| `cladefs_core::slabs::relief::Reliever::running` (Release as the thread goes, Acquire in the allocator) | only the bool. The pulse after the store is a lock (`Pulse`) and wakes waiters. |
| `virtio_extent::notices::{StatsAsks::asked, Notices::frozen}`, `Resizing::changed`'s stores | only their values. The configuration interrupt raised after a change carries the order to the guest (an eventfd, through KVM). |

## Relaxed flags and hints ordered by something else (class-1 candidates, argued safe)

| Site | Why `Relaxed` is enough |
|---|---|
| `cladefsd::in_flight::InFlight::{held, budget, governed}` | A take checks the budget and counts itself under the pool's `members` lock. What is given back is an RMW, then a notice through event-listener 5.4.2, whose `notify` always takes the list's lock and so serializes with a listener's insertion. A taker that registers and then checks again (`take`) misses no `sub`. |
| `bucket_cell::host_disk`: `Count`, `HostDisk::{allowance, headroom, full}` | counts updated by RMWs on one location each, and limits read as numbers. `full` only has the first of a run of refusals logged. Where a count must be seen across two, a fence says so (above). |
| `cladefs_core::cache`'s `CachedExtent::present`, where loaded `Relaxed`, and `used`; `ExtentCache`'s `clock`, `most_cached`, `trim_at` | eviction hints. `present` changes under the extent's `parts` lock, `SeqCst`; a Relaxed load is made with that lock held, or only skips an extent before it is taken. The clock orders uses only roughly. |
| `cladefs_core::dax::uffd::rules::Busy::{doing, since}` | a watchdog's diagnostic. The two loads may disagree with each other. |
| `bucket_cell::object_bucket::stats::Failing::on` | a hint in front of the `run` lock |
| `virtio_extent::kvm::KvmPrefault::failed` | a log-once flag (swap) |
| `local_cell::cell::LocalCell::own_unmade` | written and read by seals alone, under the state's lock |
