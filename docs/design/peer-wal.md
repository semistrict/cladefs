# Peer WAL: Process-Scoped NVMe Primary-Backup Durability

`Fsync::Wal` commits durably (surviving single-host failure and controlled shutdowns) without blocking guest `fsync` on object-storage writes and without requiring StatefulSets or persistent attached cloud disks (EBS / Hyperdisk / CSI PVCs).

## Requirements and Assumptions

1. **Hosts are pods of a Deployment** ([operating.md](../operating.md#production-a-host-is-a-pod)).
   They use ordinary local ephemeral NVMe/SSD (`[[disks]]`), which ends with the pod, and none comes back.
   No StatefulSets, PVCs, or cloud-specific zonal object stores (S3 Express / GCS Rapid) are required.
2. **Object storage is available, just slow.**
   Committing while object storage is unreachable is not a goal.
   `<C>head` conditional writes (`If-Match` / generation) are the sole authority for ownership, fencing, and backup attachment.
   Uploads drain asynchronously: a segment counts as acknowledged once a `GET <C>head` sent after its PUT finds the writer's taking still there.
3. **Asymmetry between controlled shutdown and node loss.**
   - **Controlled shutdown** (rolling deploys, scale-down, node drain): many times a day, so **zero pause and zero slowdown** on the `fsync` hot path.
     A rollout can end a writer's host and its backup's at once.
   - **Uncontrolled node loss** (power cut, kernel panic, spot preemption): rare; brief pauses and ~100 ms S3-latency fallbacks are acceptable.
4. **`f = 1` primary-backup.**
   Each open `Fsync::Wal` cell replicates to **one** remote peer backup (`Writer + 1 Backup` = 2 independent failure domains).
   Two pods on one node are not independent: the deployment keeps hosts on separate nodes.

## Process-Scoped NVMe on the Backup Peer

Each `cladefsd` process mints a single unified odd non-zero `u64` **boot ID** (`bucket_cell::Host::boot_id`, shared with host leases and ephemeral cells) in memory at startup and wipes `<disk>/peer-wal/` across its managed disks.

Treating local NVMe as process-scoped scratch (unlike `part-cache`, which persists across restarts to stay warm) gives the simplicity of RAM with the capacity of NVMe:

- **No persisted on-disk replica format.**
  Because `<disk>/peer-wal/` never survives a daemon restart, it requires no restart decoder or persisted promise file.
- **No `fdatasync` on the hot path.**
  A restarted backup gets a new `incarnation` and automatically rejects stale writers/takers.
  Appends write via `host_fs` + `O_DIRECT` (4 KiB sector-aligned, bypassing the OS page cache per the single-memory-budget rule) with **no `fdatasync`**, giving ~50–150 µs NVMe write latency, ~0 host RAM held per peer cell, and no `fdatasync` barrier stalls from other VMs on the backup host.
- **O(1) trimming.**
  Each active `(cell, epoch)` stores segment-aligned append files under `<disk>/peer-wal/<cell>/<epoch>/<seg>.log`, the bytes of extents stored on their own inside the record that names them.
  When the writer sends `Trim(seg)` after S3 acknowledges segments, the backup unlinks whole files, rewriting nothing.
- **Zero DEK/KMS exposure.**
  Writers ship already-encrypted, MAC-authenticated `LogRecord` payloads (`Runs::Held` + own-extent bytes).
  Backups never hold cell keys.

## Bucket Format

The taking record (`<C>head`) names the backup peer that may hold commits the bucket lacks: `Record::wal_peer`, an optional `WalPeer` (`crates/bucket_cell/src/layout.rs`) of the writer epoch that attached the peer, the peer daemon's incarnation, and its address.
The incarnation is what makes the name safe to act on: the same address with another incarnation is a process that holds nothing.

If the writer and its backup are both lost before the upload, a take is refused (`WalHeld`), as commits told Wal are gone.
The operator then either declares the lost boot ID (`cladefsctl declare-wal-lost`, an immutable object at `lost-wal-volumes/<boot_id>` in the root bucket for storage 15, or `lost-wal-volumes/<uuid>` for legacy storage-14 UUIDv7 peers, covering every cell attached to it), or takes one cell with `--force-drop-wal`.
The take clears `wal_peer` in the same conditional write and goes on from the uploaded state.
See [operating.md](../operating.md#permanent-double-node-loss-declare-wal-lost).

## Protocol

### 1. Steady State (`Fsync::Wal` Fast Path)

1. On its first durable commit, writer `W` picks a healthy peer `B1` of those `SetScopedPeers` named (preferring another `zone` when configured), opens a bidirectional gRPC stream (`PeerWalStream`), and CASes `<C>head.wal_peer = Some((E, B1, I1))` **before** acknowledging any commit relying on `B1` (`cas_before_ack`).
   With no peer to be had, commits wait for S3.
   On the stream's opening message (`PeerWalOpen`, for the cell and `E`), `B1` refuses if it is draining, if `E < promised_epoch[cell]`, or if an un-dropped replica of another epoch exists for `cell`, and raises `promised_epoch[cell] = max(..., E)` (`open_checks_epoch`) so a zombie writer from an older epoch can never overwrite or clobber a newer epoch's replica log.
2. On guest `fsync`, `W` writes the commit to its cell directory without `fdatasync` and sends the encrypted `LogRecord` on `B1`'s stream.
   A record past the size a peer takes waits for S3 instead.
3. `B1` verifies `self.incarnation == I1` (`check_incarnation`) and `E >= promised_epoch[cell]` (`enforce_promise`), writes via `O_DIRECT` (no `fdatasync`), and replies `Ack(commit)`.
4. `W` replies to the guest as soon as `B1` ACKs `commit` **or** S3 `Uploaded` acknowledges `commit`.
   A request other than a guest's that commits, a resize or a guest's version, is answered on the same condition (`OpenCell::make_wal_or_local`): `W`'s own disk is one failure domain.
5. Background uploads continue.
   As S3 acknowledges segments, `W` sends `Trim(seg)` on the stream so `B1` unlinks them.
   A `Trim` the stream has no room for is sent later, before the next record that needs what it frees.
6. `B1`'s ACK says that `B1` has `commit`, not the log before it, some of which `W` may never have sent: a commit `W` recovered from its own disk, or one whose `fsync` gave up waiting.
   A taker reads on from where S3's log ends, and refuses a gap.
   So `W` sends a record to a peer only if it follows the last record that peer has, or starts a segment once S3 has the log before it (`ack_only_joined`; during a handoff, S3 will have `need_cold` by the CAS that names `B2`).
   Any other record waits for S3, whose upload `W` urges, and the next segment goes to the peer again.
7. `B1` holds no more of a cell than the **recovery limit** (`RecoveryLimit`), in bytes of `B1`'s files: 1 GiB once the bucket is at storage 14, 256 MiB before (`bounded_backlog`).
   Takers of a build before 2026-12-25 refuse more than 256 MiB, as they held all they read in memory, and what `B1` acknowledged would be lost with `W`.
   None of those builds reads storage 14, so none may take a cell of a bucket at it, and later ones read any amount (section 5).
   What is left to bound is what one cell takes of `B1`'s disk, which `B1`'s own cells share, and how long a takeover takes.
   Each end goes by the storage version it last read of the bucket, and `B1` may be behind: a record that `W` sends past what `B1` still allows is refused, and `W` falls back to S3 (section 4).
   `W` counts each record against it from before it is sent until the `Trim` of its segment is on the stream, after which `B1` drops the segment before it reads anything sent later.
   A record past the limit waits, its upload and that of all before it urged, until a `Trim` makes room for it or S3 has it.
   So a cell committing faster than its bucket takes segments slows to the bucket's speed once that far ahead of it, and a commit larger than the limit is S3's alone.
   `B1` refuses a record past the limit too, for a writer of an older build, which counts nothing and then falls back to S3 (section 4).
   However little `W` is ahead, `B1` also refuses a record that would leave its disk less than its `headroom`, and a new replica on a disk within a quarter more of it.
   That much is `B1`'s own cells' to slow down in as their disk fills: were it a neighbour's backlog, their guests' writes would fail with `ENOSPC`, where `W` can wait for S3.
   And `B1` refuses a record while the part cache, evicted to make way for the records, is still more than an eighth of the `headroom` past the room left for it: a cell's own write is refused from a quarter on, and so has the rest, however slow the eviction.
   Refused, `W` falls back to S3 (section 4), which frees what `B1` held for it, and then attaches a peer that has room, if there is one.
8. A wait for S3 ends with `W`'s uploader: stopped for good, another host having taken the cell, it fails the `fsync` with why.

### 2. Controlled Backup Shutdown (Zero-Pause Make-Before-Break Handoff)

When backup `B1` receives `SIGTERM`:

1. `B1` sets `draining = true` (refusing new `PeerWalOpen` calls) while continuing to serve all active streams at full speed, and pushes `DrainRequested` on every active stream.
2. Each writer `W` selects a fresh non-draining peer `B2` (`I2`), opens a stream to `B2` while commits go on through `B1`, and then sets the watermark `T`, one past the last commit it sent:
   - `W` **tees** commits `>= T` to **both** `B1` and `B2`, waiting for both ACKs (latency `max(RTT_B1, RTT_B2)` ≈ 0.5–1.5 ms — zero pause).
   - `B2` can use a segment only from its start, where its log header is.
     So a commit that goes on with a segment begun before `B2` attached goes to `B1` alone, and raises `need_cold`, the commit S3 must reach before the swap, from `T - 1` to that commit (`extend_need_cold_on_old_only`).
     So does one whose append to `B2` failed.
   - `W` urges its background `Uploader` to upload everything up to `need_cold` (~100 ms off the hot path).
   - Only once S3 acknowledges `cold >= need_cold` (`handoff_waits_cold_watermark`)—guaranteeing `B2` and S3 hold 100% of the log between them without copying old logs from `W`—`W` issues a single background CAS on `<C>head` swapping `wal_peer: B1 -> B2`, continuing to dual-ack `B1 & B2` while the CAS is in flight (`dual_ack_until_cas_done`).
     From its issue on, no commit goes to `B1` alone (`handoff_old_only_before_cas`): the head may name `B2` already, and a taker would read `B2`, which lacks it.
     Such a commit waits for S3.
   - Once the CAS succeeds, `W` stops sending to `B1` and sends `Drop` (`drop_after_cas`).
   - `W` may give a handoff up only before the CAS is issued (`abort_only_before_cas`): after, which peer the head names is not known until the CAS answers.
   - With no `B2` to be had, `W` stops sending to `B1`, waits for S3 to have every commit, clears `wal_peer`, and drops `B1`.
     Its stream to `B1` stays open meanwhile: closed, `B1` would take the cell for an orphan (section 6) and fence `W`.
3. Beside all this, `B1` closes and uploads the cells it is itself the writer of.
   Neither waits for the other: a replica that never goes takes no time from `B1`'s own cells, whose last commits may be on no other disk.
   `B1` refuses every other peer call as its drain begins, but answers Peer WAL calls until its last replica is dropped: a writer cut off before would be taken for lost, and its cell taken from it.
4. Once every replica is dropped (typically 150–400 ms) and its own cells are uploaded, `B1` exits cleanly.
   Past the drain's deadline it exits all the same, and the writers left fall back as for a lost backup.

### 3. Controlled Writer Shutdown

The host's VMs move to other hosts first, before `W` gets `SIGTERM`.
For the cells still open then, `W` closes them, uploads the remaining tail to S3, CASes `<C>head.wal_peer = None` once S3 has every commit (`detach_waits_cold_ack`), sends `Drop` to `B1`, and exits cleanly.

### 4. Uncontrolled Backup Loss (Brief S3 Fallback)

1. An append to `B1` fails: the stream broke, `B1` refused it, or no ACK came within 5 s.
   Or `B1`'s end of the stream ends with no append waiting, which an idle `W` hears too: `B1` can't drain while `<C>head` names it.
2. `W` marks `B1` failed, urges immediate S3 upload, and lets waiting `fsync`s complete via S3 `Uploaded` (~50–150 ms).
3. Once S3 acknowledges `cold >= max_acked_on_B1` (`failover_waits_cold_ack`), `W` CASes `<C>head.wal_peer: B1 -> None`, attaches a fresh peer `B2` as in the steady state (no commit acknowledged via `B2` until the CAS naming it succeeds), and resumes sub-ms peer `fsync`.

### 5. Uncontrolled Writer Loss (S3-Assisted Recovery)

1. Replacement host `T` reads `<C>head` and, if `wal_peer = Some((E, B1, I1))`, **verifies `B1` (`PeerWalCheck`, `inc == I1`) before bumping `<C>head.epoch`** (`check_peer_before_take`).
   If `B1` is unreachable or has a different incarnation (and is not declared lost), `T` refuses the take without touching `<C>head`—preventing a spurious takeover from fencing a live writer `W` that still holds the only surviving copy of commits after a backup crash.
2. `T` executes `Take` on `<C>head`: `epoch: E -> E+1`, **preserving** `wal_peer = Some((E, B1, I1))` (`preserve_peer_on_take`).
3. `T` calls `PeerWalFenceAndRead(cell, new_epoch = E+1, expected_incarnation = I1)` on `B1`.
4. `B1` checks `self.incarnation == I1`, sets `promised_epoch[cell] = max(..., E+1)` **before** reading (`fence_before_read`), and streams back all records it holds, reading each as `T` takes it.
5. `T` validates every record's MAC under the cell's keys as it comes, and that each extent stored on its own is the one the record names, whole; skips the segments S3 has; refuses a gap, between S3's log and `B1`'s or within `B1`'s; and writes the rest to its cell directory.
   Neither host holds more than a few records in memory, however far S3 is behind.
   - The records go where their segments' logs are, without the logs' headers, which are written last, once `T` has every record and the extents they name are durable: in order, each made durable, its records with it, before the next.
     A log without its header is none, so a takeover that a crash or `B1`'s loss cuts short leaves nothing that `T`'s next opening of the cell takes for the cell's.
   - A log of the cell that `T` has already stays until `T` knows that `B1` has more: `T` reads all of `B1`'s once first, only checking it, and then refuses a `B1` that gives less when read again.
   - Whatever ends a takeover, `T` removes what it wrote; what a crash leaves goes before the next reads `B1`.
   - `B1` counts a segment's file on its disk until nobody reads it, so that one dropped or trimmed while a slow `T` reads it doesn't make room that isn't there.
   - A record that doesn't come for 30 s ends the takeover, which is refused as for a `B1` that is away; the takeover as a whole has no deadline.
6. `T` **uploads the recovered tail to S3** in epoch `E+1` (`upload_before_clear`).
7. Only after S3 acknowledges the recovered tail does `T` CAS `<C>head.wal_peer` to `None` and send `Drop` to `B1`.
   Until then its own commits wait for S3; after, the next one attaches a fresh backup.

**What a power loss leaves of `W`'s own log is a prefix of its commits**, and may be none of them.
A `Wal` flush syncs nothing, so a power loss may keep any of its writes and lose the rest, in any order.
An opening takes nothing it finds for durable because something written after it is there:

- A commit's record may be there without a large extent it names, which is a file of its own, or with one that is torn.
  Recovery reads each such extent that the bucket may lack, and ends the log before the first record that lacks one (`LogRecord::holds_own`).
  Only a record that says its data was synced before it is taken at its word, as an ordinary flush's are: an extent missing then is a disk's loss, and the cell does not open.
- Several segments are framed and made durable together, and a later one's framed file may be there without an earlier one's.
  Recovery tells so by the earlier segment's raw file and log, which an ordinary flush has synced.
  A `Wal` flush has not, and says so, and the framing syncs what it needs first (`Segments::unsynced_entries`, `Segments::has_durable_log`).
- What recovery keeps, it makes durable before it removes what it kept it from, the extents it names among it: from then on this disk may be the only one that has it.
  It frames one segment after another, each durable before the next, since nothing else may say that an earlier one is missing (`Recovered::close`).
- An extent of a commit that was lost leaves its number to another.
  An opening makes the old file's removal durable before it gives the number out, or a power loss could bring the old file back for the new commit's record (`Segments::open`).
  So does a commit that follows a failed one, whose extents' files its failure removed (`LocalCell::make_own`).
  It frames no raw file in place that the failed one did, or the file would be the old one still (`Uncommitted::framed_in_place`).

**A host whose own log is whole needs no `B1`** (`skip_peer_only_if_whole`).
A `Wal` commit is answered for once `B1` has it, which may be before it is local, so a log that a crash left on a disk may lack commits that `B1` has, and reads no different.
But a host that closed the cell with every commit local knows that its log and S3 hold all there is, and remembers it in memory (`local_cell`'s `WholeLogs`); a hand-over's offer carries it to the target with the log (`whole_through`, the log's last commit).
Such a host takes the cell without steps 1, 3 and 4, uploads the tail from its own disk, and clears `wal_peer` as in step 6, whether `B1` is there, lost or restarted.
That holds only while no other directory's writer took the cell since (`whole_only_while_named`): the head names that directory still, and either its epoch is at most one past the one the log was whole at or `head.wal_peer` still names the same writer epoch this closed log ended at (so repeated orphan self-drain retries by `B1` never disown `W`'s complete local log).
A log short of the commit it was whole through is not whole either.
A target that restarted hears of it again when the hand-over is asked for again, and takes the source's word as long as `<C>head` names no backup peer attached since the offer (`said_while_same_peer`): whoever took the cell since then, the target's own upload included, answered for nothing by a peer of its own.
A daemon that restarted knows nothing of its cells' logs, and asks `B1`.

A take whose `B1` restarted with a fresh incarnation is refused with `WalRestarted`, as waiting for `B1` to come back can never recover the wiped NVMe replica.
Any other refusal from `B1` (such as a local disk read error) is reported as `WalUnreadable`, and unattended drain keeps retrying transient errors.

### 6. Orphan Self-Drain on `B1`

A `W` whose record `B1` refused isn't dead: `B1` answers nothing more on its stream, but reads on, its `Trim`s and `Drop` included, and takes `W` for lost only once the stream itself ends.
`W` may have opened another stream to `B1` in the same epoch by then: the last one opened alone appends to the replica, trims it, drops it or leaves it lost, whatever the earlier ones still say.
If `W` dies and no host takes the cell, `B1` holds the only copy of its tail.
So `B1` waits a grace period after `W`'s stream disconnects, 60 s, long enough that it doesn't fence a live `W` paused for a live migration or reopening (2 s once `B1` is itself draining), then checks `<C>head`.
It knows its own replica there by the epoch and the incarnation alone, never by the address: `W` dialled `B1` by the name its peer list gave, which needn't be the one `B1` is configured with.
- If `head.wal_peer != Some((E, B1, I1))`: `B1` deletes the local replica files, unless `W` opened another stream to it meanwhile.
  It does so for a fenced replica too (`sweep_fenced`): the `T` that fenced it sends its `Drop` once, which is lost if `T` dies first or `B1` is out of reach.
- If it does, but `head.epoch` is past `E` under a holder other than `B1`'s own stable self-drain holder, or a hand-over is under way: another host has the cell or is taking it, and recovers the tail.
  `B1` keeps the replica (`sweep_checks_head`), leaves the head alone, and looks again.
- Else `B1` performs the standard `Take -> Fence(self) -> Upload -> Clear(None) -> Drop(self)` recovery in the background, freeing its disk space and closing the single-copy vulnerability window.
  Its take is conditional on the head still naming `(E, B1, I1)` at the observed `head.epoch`, so that it never fences a live replacement writer, and failed attempts retry with bounded exponential backoff under `B1`'s stable per-replica self-drain holder.
  The head goes on naming `W`'s directory (`orphan_drain_keeps_home`): `B1` only uploads for the cell, and if it goes before it did, `W`'s host still has the cell and its log, to upload or to be told that `B1` is lost.

## Formal Verification

The protocol—takes, zombie writers, appends, the zero-pause `B1 -> B2` handoff, backup crashes, writer crashes, daemon restarts (new incarnations), orphan self-drain, closed cells opened again or moved with their logs, and operator loss declarations—is model-checked by [`spec_models::peer_wal`](../../crates/spec_models/src/peer_wal.rs) (`bazel test //crates/spec_models:peer_wal_spec_test`).
Each rule named above has a spec mutation that removes it and must break an invariant.
