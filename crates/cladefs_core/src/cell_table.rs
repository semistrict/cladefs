// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The extent daemon's cells (`crate::cladefsd`), by the keys that name them
//! (`cladefsd::cells::cell_dir_key`): one table, whose entry for a key says all there is of its
//! cell (TASK-160.8): the cell in memory, if it is, and who holds it, a connection writing it or the
//! daemon working on it. Five owners said so before, kept in step by hand, which TASK-79.34, 150.5,
//! 54, 79.84, 79.95, 92.5, 79.103 and 79.36 came of.
//!
//! A cell has one holder at a time, whose hold ([`Hold`]) is a value that lets the cell go as it is
//! dropped: a connection's, from its `OPEN` until it is gone; the daemon's, while it syncs, resizes or
//! makes a version of a cell no connection writes. A connection whose VM process is gone, still holding its
//! cell, lets it go to the next that asks, as a VM restored from a snapshot at once opens its VM's
//! cell (TASK-39.1).
//!
//! The cell in memory outlives its holder. Whoever holds the cell next finds it there
//! ([`Hold::cell`]) and uses it as it is, or, where none is, brings it into memory
//! ([`Hold::opened`]), once at a time. Only a holder closes it, and says so ([`Hold::closed`]): what
//! closes a cell nobody holds, once all it has is uploaded, holds it first, and only if nobody did
//! since it looked ([`CellTable::close_once_unheld`]), so that no holder waits for what it wrote to
//! be uploaded.
//!
//! Generic over its connections and cells, so that its tests run it with models of them: under
//! Shuttle (awslabs/shuttle), with the `shuttle` feature, whose scheduler chooses every interleaving
//! of the threads writing, working on and closing a cell as its writer's VM process goes (TASK-44.6).

use crate::Errno;
use event_listener::{Event, EventListener};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;
#[cfg(any(test, feature = "testing"))]
use std::time::Instant;

#[cfg(feature = "shuttle")]
use shuttle::sync::Mutex;
#[cfg(not(feature = "shuttle"))]
use std::sync::Mutex;

/// The rules the table relies on, each of which its Shuttle tests show to be needed by turning it
/// off.
#[derive(Clone, Copy, Debug)]
pub struct Rules {
    /// A cell held by a holder that isn't going holds no other.
    pub one_holder: bool,
    /// Letting a cell go wakes those waiting to hold it.
    pub release_wakes: bool,
    /// The cell in memory stays as its holder lets the cell go.
    pub cells_outlive_holders: bool,
    /// What closes a cell once it is uploaded closes it only if nobody held it since.
    pub held_since_stays: bool,
    /// A shrink waits for the guest to agree.
    pub guest_agrees: bool,
    /// A connection's resizes of its cell run one at a time (TASK-79.41).
    pub resizes_one_at_a_time: bool,
    /// A resize goes through the cell's open writer or holds its path (TASK-79.34).
    pub through_holder: bool,
}

impl Rules {
    pub const ALL: Self = Self {
        one_holder: true,
        release_wakes: true,
        cells_outlive_holders: true,
        held_since_stays: true,
        guest_agrees: true,
        resizes_one_at_a_time: true,
        through_holder: true,
    };
}

#[cfg(not(feature = "shuttle"))]
fn rules() -> Rules {
    Rules::ALL
}

#[cfg(feature = "shuttle")]
static RULES: std::sync::Mutex<Rules> = std::sync::Mutex::new(Rules::ALL);

#[cfg(feature = "shuttle")]
fn rules() -> Rules {
    *RULES.lock().unwrap()
}

/// Sets the rules, for the Shuttle tests of what uses the table.
#[cfg(all(test, feature = "shuttle"))]
pub fn set_rules(rules: Rules) {
    *RULES.lock().unwrap() = rules;
}

/// `future`'s output, unless `wait` passes first (`None`). Under Shuttle, where time doesn't
/// pass, it waits for ever: what never wakes it is a deadlock, which Shuttle reports.
pub async fn within<F: std::future::Future>(wait: Duration, future: F) -> Option<F::Output> {
    #[cfg(feature = "shuttle")]
    {
        let _ = wait;
        Some(future.await)
    }
    #[cfg(not(feature = "shuttle"))]
    {
        // Timed out: none, as its callers ask.
        tokio::time::timeout(wait, future).await.ok()
    }
}

/// Awaits `listener` without a deadline while periodically logging what is still holding `key`
/// so an unexpected `CLOSE_WAIT` stall surfaces in daemon logs instead of hanging silently
/// (board 18707).
#[cfg(not(feature = "shuttle"))]
async fn wait_unbounded(
    listener: EventListener,
    key: &Path,
    mut describe: impl FnMut() -> String,
) -> Option<()> {
    const INITIAL_WARN: Duration = Duration::from_secs(30);
    const MAX_WARN: Duration = Duration::from_secs(300);
    let started = tokio::time::Instant::now();
    let mut interval = INITIAL_WARN;
    tokio::pin!(listener);
    loop {
        match crate::caller::until_gone(within(interval, &mut listener)).await {
            None => return None,
            Some(Some(())) => return Some(()),
            Some(None) => {
                log::warn!(
                    "cladefs: cell_table claim still waiting on {} after {:?} ({})",
                    key.display(),
                    started.elapsed(),
                    describe()
                );
                interval = interval.saturating_mul(2).min(MAX_WARN);
            }
        }
    }
}

/// Waits for `released`, on this thread, until `deadline` (for ever, if none): whether it came.
/// Under Shuttle, where time doesn't pass, it waits for ever, as [`within`] does, the scheduler's
/// thread blocked on Shuttle's terms. cladefs: the table's tests' claims alone, on their threads
/// ([`CellTable::hold`]); the daemon's and the FUSE mount's await theirs ([`within`], board 2946).
#[cfg(any(test, feature = "testing"))]
fn wait_blocking(released: EventListener, deadline: Option<Instant>) -> bool {
    #[cfg(feature = "shuttle")]
    {
        let _ = deadline;
        shuttle::future::block_on(released);
        true
    }
    #[cfg(not(feature = "shuttle"))]
    {
        use event_listener::Listener as _;
        local_cell::blocks!("a hold of a cell, waiting for its holder on this thread");
        match deadline {
            None => {
                released.wait();
                true
            }
            Some(deadline) => released.wait_deadline(deadline).is_some(),
        }
    }
}

/// A connection writing a cell.
pub trait Writer: Send + Sync {
    /// Whether it is going: its VM process gone, it lets its cell go to the next that asks.
    fn going(&self) -> bool;
}

/// The cells, by their keys: an entry each, while anything holds a cell or it is in memory.
pub struct CellTable<C: ?Sized, S> {
    inner: Arc<Mutex<Inner<C, S>>>,
}

impl<C: ?Sized, S> Clone for CellTable<C, S> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

struct Inner<C: ?Sized, S> {
    entries: HashMap<PathBuf, Entry<C, S>>,
    /// What says a cell is let go, to those waiting to hold it, on threads or not, by its key:
    /// woken as its holder lets it go, and none of another's, as every cell's were, at each
    /// cell's letting go (TASK-92.5). From the first that waits until then.
    waiting: HashMap<PathBuf, Event>,
    /// Under Shuttle: live [`Hold`]s per key and whether any key ever had two at once (board
    /// 10956). Counted under `inner`'s lock where holds are issued and released: counting outside
    /// it lets a releasing holder decrement before `Hold::drop` takes the lock, or a claim passing
    /// a going connection drop that connection (and its hold) before returning the new hold.
    #[cfg(all(test, feature = "shuttle"))]
    live_holds: HashMap<PathBuf, usize>,
    #[cfg(all(test, feature = "shuttle"))]
    two_holders: bool,
}

/// A key's entry: who holds its cell, and the cell in memory; one of them at least.
struct Entry<C: ?Sized, S> {
    holder: Option<Holder<C>>,
    /// The cell in memory, from its opening to its close, whoever holds it meanwhile.
    cell: Option<Arc<S>>,
    /// How many times the cell was held while this entry stood, the hold of it now among them.
    holds: u64,
    /// Woken as the cell is let go, for what waits for nobody to hold it ([`CellTable::unheld`]),
    /// which is none of those who wait to hold it.
    let_go: Event,
}

/// Who holds a cell.
enum Holder<C: ?Sized> {
    /// A connection writing it, from its `OPEN` on.
    Writer(Weak<C>),
    /// The daemon, to work on it.
    Daemon,
    /// The daemon's FUSE mount, which shows it (TASK-475.3): nothing else waits for it, until the
    /// mount lets it go, as it detaches the cell.
    Mounted,
}

/// Who asks to hold a cell.
enum Claim<C: ?Sized> {
    /// The daemon, to work on it.
    Daemon,
    /// The daemon, unless a connection not going writes it, which the daemon then works through.
    DaemonOrWriter,
    /// A connection, to write it.
    Writer(Weak<C>),
    /// cladefs: the daemon's FUSE mount, to attach it (TASK-475.3).
    #[cfg_attr(madsim, allow(dead_code, reason = "used only outside madsim builds"))]
    Mount,
}

/// What a claim got: the cell held, with, past [`Rules::one_holder`], the connection holding it,
/// which it passed: dropped once the table's lock is, as a [`Refused`]'s; or the connection writing
/// it.
enum Claimed<C: ?Sized> {
    Held { _passed: Option<Arc<C>> },
    Writer(Arc<C>),
}

/// Why a claim failed, with the connection holding the cell, if one does: dropped once the
/// table's lock is, as a connection, dropped last, lets its cell go, which takes the lock.
enum Refused<C: ?Sized> {
    /// A connection not going writes it: `EBUSY`.
    Busy(Arc<C>),
    /// A connection going holds it, or the daemon, which lets it go soon.
    Wait(Option<Arc<C>>),
    /// cladefs: the mount has it attached, which it lets go only as asked to (TASK-475.3): `EBUSY`,
    /// at once.
    Now,
}

/// A cell held, by a connection writing it or by the daemon working on it, which nothing else
/// holds until it is dropped: it lets the cell go then, and those waiting to hold it may. The cell
/// in memory stays ([`Rules::cells_outlive_holders`]).
#[must_use = "a cell held is let go as its hold is dropped"]
pub struct Hold<C: ?Sized, S> {
    table: CellTable<C, S>,
    key: PathBuf,
}

/// A cell a connection writes, or held by the daemon ([`CellTable::writer_or_hold`]).
pub enum Holding<C: ?Sized, S> {
    Writer(Arc<C>),
    Held(Hold<C, S>),
}

impl<C: ?Sized, S> Default for Entry<C, S> {
    fn default() -> Self {
        Self { holder: None, cell: None, holds: 0, let_go: Event::new() }
    }
}

impl<C: ?Sized, S> Entry<C, S> {
    /// Whether `cell` is the one in memory.
    fn has(&self, cell: &Weak<S>) -> bool {
        self.cell.as_ref().is_some_and(|open| Weak::as_ptr(cell) == Arc::as_ptr(open))
    }
}

impl<C: Writer + ?Sized, S> Entry<C, S> {
    /// What a claim of the cell meets, if anything holds it: a connection not going, or a
    /// connection going, or the daemon, which let it go soon.
    fn refusal(&self) -> Option<Refused<C>> {
        match self.holder.as_ref()? {
            Holder::Writer(connection) => Some(match connection.upgrade() {
                Some(writer) if !writer.going() => Refused::Busy(writer),
                going => Refused::Wait(going),
            }),
            Holder::Daemon => Some(Refused::Wait(None)),
            Holder::Mounted => Some(Refused::Now),
        }
    }
}

impl<C: Writer + ?Sized, S> Inner<C, S> {
    /// Holds the cell `key` names for `claim`, if it may now: unless a connection not going
    /// writes it, which fails, or a connection going holds it, or the daemon, which is waited for.
    fn claim(&mut self, key: &Path, claim: &Claim<C>) -> Result<Claimed<C>, Refused<C>> {
        let passed = match (self.entries.get(key).and_then(Entry::refusal), claim) {
            (Some(Refused::Busy(writer)), Claim::DaemonOrWriter) => {
                return Ok(Claimed::Writer(writer));
            }
            (Some(Refused::Busy(writer)), _) if !rules().one_holder => Some(writer),
            (Some(Refused::Wait(going)), _) if !rules().one_holder => going,
            (Some(refused), _) => return Err(refused),
            (None, _) => None,
        };
        self.hold(
            key,
            match claim {
                Claim::Writer(connection) => Holder::Writer(connection.clone()),
                Claim::Daemon | Claim::DaemonOrWriter => Holder::Daemon,
                Claim::Mount => Holder::Mounted,
            },
        );
        Ok(Claimed::Held { _passed: passed })
    }
}

impl<C: ?Sized, S> Inner<C, S> {
    /// `holder` holds the cell `key` names from now on.
    fn hold(&mut self, key: &Path, holder: Holder<C>) {
        let entry = self.entries.entry(key.to_owned()).or_default();
        entry.holder = Some(holder);
        entry.holds += 1;
        #[cfg(all(test, feature = "shuttle"))]
        {
            let count = self.live_holds.entry(key.to_owned()).or_default();
            *count += 1;
            if *count > 1 {
                self.two_holders = true;
            }
        }
    }

    /// Wakes those waiting to hold the cell `key` names.
    fn wake(&mut self, key: &Path) {
        if let Some(released) = self.waiting.remove(key) {
            released.notify(usize::MAX);
        }
    }
}

impl<C: ?Sized, S> Default for CellTable<C, S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: ?Sized, S> CellTable<C, S> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: HashMap::new(),
                waiting: HashMap::new(),
                #[cfg(all(test, feature = "shuttle"))]
                live_holds: HashMap::new(),
                #[cfg(all(test, feature = "shuttle"))]
                two_holders: false,
            })),
        }
    }

    /// The connection writing the cell `key` names, if one does, going or not.
    pub fn writer(&self, key: &Path) -> Option<Arc<C>> {
        match self.inner.lock().unwrap().entries.get(key)?.holder.as_ref()? {
            Holder::Writer(connection) => connection.upgrade(),
            Holder::Daemon | Holder::Mounted => None,
        }
    }

    /// The cell in memory at `key`, if it is, whoever holds it.
    pub fn cell(&self, key: &Path) -> Option<Arc<S>> {
        self.inner.lock().unwrap().entries.get(key)?.cell.clone()
    }

    /// The cells in memory, by their keys.
    pub fn cells(&self) -> Vec<(PathBuf, Arc<S>)> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<_> = (inner.entries.iter())
            .filter_map(|(key, entry)| Some((key.clone(), entry.cell.clone()?)))
            .collect();
        // Deterministic order across runs regardless of `HashMap`'s random hasher (madsim).
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// How many cells connections write.
    pub fn writers(&self) -> usize {
        let inner = self.inner.lock().unwrap();
        let writes = |entry: &&Entry<C, S>| matches!(&entry.holder, Some(Holder::Writer(connection)) if connection.strong_count() > 0);
        inner.entries.values().filter(writes).count()
    }

    /// Whether something waits to hold the cell `key` names.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_waited_for(&self, key: &Path) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.waiting.get(key).is_some_and(|released| released.total_listeners() > 0)
    }

    /// Whether nothing holds a cell, and none is in memory.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().entries.is_empty()
    }

    /// Whether two [`Hold`]s for any key ever overlapped under `inner`'s lock (board 10956).
    #[cfg(all(test, feature = "shuttle"))]
    pub fn two_holders(&self) -> bool {
        self.inner.lock().unwrap().two_holders
    }

    /// Closes `cell`, brought into memory at `key`, once nobody holds it and all it has is uploaded:
    /// waits for nobody to hold it, then for `uploaded`, given it as it is then; and, unless it was
    /// held meanwhile, which has it wait anew, `close`s it, held. It returns once it did, or once
    /// something else closed it. Meanwhile it keeps nobody from holding the cell.
    pub async fn close_once_unheld<U, D>(
        &self,
        key: &Path,
        cell: Weak<S>,
        uploaded: impl Fn(Arc<S>) -> U,
        close: impl FnOnce(Hold<C, S>, Arc<S>) -> D,
    ) where
        U: Future<Output = ()>,
        D: Future<Output = ()>,
    {
        while let Some(holds) = self.unheld(key, &cell).await {
            let Some(open) = cell.upgrade() else { return };
            uploaded(open).await;
            let Some(hold) = self.hold_if_unheld_since(key, &cell, holds) else { continue };
            if let Some(cell) = hold.cell() {
                close(hold, cell).await;
            }
            return;
        }
    }

    /// Returns once nobody holds the cell `key` names, with how many times it was held by then, for
    /// [`CellTable::hold_if_unheld_since`]; none once `cell` isn't the one in memory there any more.
    async fn unheld(&self, key: &Path, cell: &Weak<S>) -> Option<u64> {
        loop {
            let let_go = {
                let inner = self.inner.lock().unwrap();
                let entry = inner.entries.get(key)?;
                if !entry.has(cell) {
                    return None;
                }
                if entry.holder.is_none() {
                    return Some(entry.holds);
                }
                entry.let_go.listen()
            };
            let_go.await;
        }
    }

    /// Holds the cell `key` names for the daemon, if `cell` is the one in memory there, which
    /// nobody holds, nor did since it was held `holds` times ([`CellTable::unheld`]): what it was
    /// found to be then, it is still.
    fn hold_if_unheld_since(&self, key: &Path, cell: &Weak<S>, holds: u64) -> Option<Hold<C, S>> {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.entries.get(key)?;
        if !entry.has(cell)
            || entry.holder.is_some()
            || (rules().held_since_stays && entry.holds != holds)
        {
            return None;
        }
        inner.hold(key, Holder::Daemon);
        drop(inner);
        Some(self.held(key))
    }

    /// Lets the cell `key` names go, its hold dropped: the cell in memory stays; those waiting for
    /// it alone are woken.
    fn release(&self, key: &Path) {
        let mut inner = self.inner.lock().unwrap();
        #[cfg(all(test, feature = "shuttle"))]
        if let Some(count) = inner.live_holds.get_mut(key) {
            *count -= 1;
            if *count == 0 {
                inner.live_holds.remove(key);
            }
        }
        let Some(entry) = inner.entries.get_mut(key) else { return };
        entry.holder = None;
        entry.let_go.notify(usize::MAX);
        let forgotten = match entry.cell.is_some() && rules().cells_outlive_holders {
            true => None,
            false => inner.entries.remove(key),
        };
        if rules().release_wakes {
            inner.wake(key);
        }
        drop(inner);
        // Without the lock: a cell may close as it is dropped.
        drop(forgotten);
    }

    fn held(&self, key: &Path) -> Hold<C, S> {
        Hold { table: self.clone(), key: key.to_owned() }
    }
}

impl<C: Writer + ?Sized, S> CellTable<C, S> {
    /// Holds the cell `key` names, for the daemon: once its holder, if it has one, lets it go,
    /// if that holder is going, or is the daemon, waiting at most `wait` (for ever, if none);
    /// unless a connection not going writes it, which fails with `EBUSY`. It blocks: the table's
    /// tests', whose threads the models schedule; the daemon holds no thread as it waits
    /// ([`CellTable::hold_async`], doc-24).
    #[cfg(any(test, feature = "testing"))]
    pub fn hold(&self, key: &Path, wait: Option<Duration>) -> Result<Hold<C, S>, Errno> {
        let deadline = wait.map(|wait| Instant::now() + wait);
        loop {
            let can_wait = deadline.is_none_or(|deadline| Instant::now() < deadline);
            let released = match self.try_claim(key, &Claim::Daemon, can_wait)? {
                Ok(_) => return Ok(self.held(key)),
                Err(released) => released,
            };
            if !wait_blocking(released, deadline) {
                return Err(Errno::EBUSY);
            }
        }
    }

    /// Holds the cell `key` names, for the daemon, as [`CellTable::hold`] does, waiting at most
    /// `wait`: a future, which holds no thread while it waits (TASK-43.6).
    pub async fn hold_async(&self, key: &Path, wait: Duration) -> Result<Hold<C, S>, Errno> {
        self.claim_hold(key, Claim::Daemon, wait).await
    }

    /// Attempts to hold the cell `key` names for the daemon without waiting; returns `None` if
    /// another holder currently claims it.
    pub fn try_hold(&self, key: &Path) -> Option<Hold<C, S>> {
        match self.try_claim(key, &Claim::Daemon, false) {
            Ok(Ok(_)) => Some(self.held(key)),
            // A failed or timed-out claim grants no hold.
            Ok(Err(_)) | Err(_) => None,
        }
    }

    /// Holds the cell `key` names, for `connection` to write it, as [`CellTable::hold_async`]
    /// does.
    pub async fn hold_to_write(
        &self,
        key: &Path,
        connection: Weak<C>,
        wait: Duration,
    ) -> Result<Hold<C, S>, Errno> {
        self.claim_hold(key, Claim::Writer(connection), wait).await
    }

    /// cladefs: holds the cell `key` names for the daemon's FUSE mount, to attach it (TASK-475.3),
    /// as [`CellTable::hold`] holds it for the daemon, waiting at most `wait`: `EBUSY` at once if a
    /// connection not going writes it, or the mount has it already. Until the hold is dropped, every
    /// claim of it fails with `EBUSY` at once, waiting for nothing: the mount lets it go only as it
    /// detaches its cell. Awaited, holding no thread (board 2946).
    #[cfg_attr(madsim, allow(dead_code, reason = "used only outside madsim builds"))]
    pub async fn hold_mounted(&self, key: &Path, wait: Duration) -> Result<Hold<C, S>, Errno> {
        self.claim_hold(key, Claim::Mount, wait).await
    }

    /// Holds the cell `key` names for `claim`, which no connection's writing it answers.
    async fn claim_hold(
        &self,
        key: &Path,
        claim: Claim<C>,
        wait: Duration,
    ) -> Result<Hold<C, S>, Errno> {
        match self.claim_async(key, claim, wait).await? {
            Claimed::Held { .. } => Ok(self.held(key)),
            Claimed::Writer(_) => unreachable!("a claim of the cell alone got its writer"),
        }
    }

    /// The connection writing the cell `key` names, if one does that isn't going; or, if none
    /// does, the cell held for the daemon. `EBUSY` if a connection going holds it, or the
    /// daemon: one going would carry out no request of its guest's, which is gone (TASK-79.34).
    /// The tests' ([`Self::writer_or_hold_async`]).
    #[cfg(any(test, feature = "testing"))]
    pub fn writer_or_hold(&self, key: &Path) -> Result<Holding<C, S>, Errno> {
        match self.try_claim(key, &Claim::DaemonOrWriter, false)? {
            Ok(claimed) => Ok(self.holding(key, claimed)),
            Err(_) => Err(Errno::EBUSY),
        }
    }

    /// The connection writing the cell `key` names, if one does that isn't going; or, if none
    /// does, the cell held for the daemon: once a connection going, or the daemon, lets it go,
    /// waiting at most `wait` (`EBUSY`), holding no thread meanwhile.
    pub async fn writer_or_hold_async(
        &self,
        key: &Path,
        wait: Duration,
    ) -> Result<Holding<C, S>, Errno> {
        let claimed = self.claim_async(key, Claim::DaemonOrWriter, wait).await?;
        Ok(self.holding(key, claimed))
    }

    /// Resizes the cell at `key` to `new_capacity` bytes: through its open writer if a connection
    /// writes it, else holding its path, waited for `wait` at most (`EBUSY`), with the cell
    /// `from_hold` finds or brings into memory, which has the hold until it is dropped: `capacity`
    /// checks that a cell nobody writes is not shrunk (`EBUSY`), and `set` updates its capacity
    /// (TASK-44.6, TASK-79.34).
    pub async fn resize_cell<H, FutW, FutH>(
        &self,
        key: &Path,
        wait: Duration,
        new_capacity: u64,
        resize_writer: impl FnOnce(Arc<C>, u64) -> FutW,
        from_hold: impl FnOnce(Option<Hold<C, S>>) -> FutH,
        capacity: impl FnOnce(&H) -> Result<(u64, u64), Errno>,
        set: impl AsyncFnOnce(&H, u64) -> Result<(), Errno>,
    ) -> Result<(), Errno>
    where
        FutW: std::future::Future<Output = Result<(), Errno>>,
        FutH: std::future::Future<Output = Result<H, Errno>>,
    {
        let hold = match rules().through_holder {
            true => match self.writer_or_hold_async(key, wait).await? {
                Holding::Writer(writer) => return resize_writer(writer, new_capacity).await,
                Holding::Held(hold) => Some(hold),
            },
            false => None,
        };
        let held = from_hold(hold).await?;
        let (current, _) = capacity(&held)?;
        if new_capacity < current {
            return Err(Errno::EBUSY);
        }
        set(&held, new_capacity).await
    }

    fn holding(&self, key: &Path, claimed: Claimed<C>) -> Holding<C, S> {
        match claimed {
            Claimed::Held { .. } => Holding::Held(self.held(key)),
            Claimed::Writer(writer) => Holding::Writer(writer),
        }
    }

    /// Claims the cell `key` names for `claim` now; or, if its holder lets it go soon and
    /// `can_wait` is true, says what tells it did: `EBUSY` if `can_wait` is false or a connection
    /// not going writes it.
    fn try_claim(
        &self,
        key: &Path,
        claim: &Claim<C>,
        can_wait: bool,
    ) -> Result<Result<Claimed<C>, EventListener>, Errno> {
        let mut inner = self.inner.lock().unwrap();
        let (tried, refused) = match inner.claim(key, claim) {
            Ok(claimed) => (Ok(Ok(claimed)), None),
            Err(Refused::Wait(going)) if can_wait => {
                let released = inner.waiting.entry(key.to_owned()).or_default().listen();
                (Ok(Err(released)), going)
            }
            Err(Refused::Wait(going)) => (Err(Errno::EBUSY), going),
            Err(Refused::Busy(writer)) => (Err(Errno::EBUSY), Some(writer)),
            Err(Refused::Now) => (Err(Errno::EBUSY), None),
        };
        drop(inner);
        drop(refused);
        tried
    }

    /// Human-readable description of whatever currently occupies `key`, for periodic stall logs.
    #[cfg(not(feature = "shuttle"))]
    fn describe_holder(&self, key: &Path) -> String {
        let (writer, in_memory) = {
            let inner = self.inner.lock().unwrap();
            let Some(entry) = inner.entries.get(key) else { return "no entry".to_owned() };
            let in_memory = if entry.cell.is_some() { ", in memory" } else { "" };
            match &entry.holder {
                None => return format!("unheld{in_memory}"),
                Some(Holder::Daemon) => return format!("the daemon's{in_memory}"),
                Some(Holder::Mounted) => return format!("mounted{in_memory}"),
                Some(Holder::Writer(connection)) => (connection.upgrade(), in_memory),
            }
        };
        match writer {
            Some(writer) => format!("a writer's, going={}{in_memory}", writer.going()),
            None => format!("a writer's, its connection gone{in_memory}"),
        }
    }

    /// Claims the cell `key` names, waiting at most `wait` (`EBUSY` then) or until its control
    /// call's caller gives up (`ECONNABORTED`, [`crate::caller::until_gone`], board 14867),
    /// holding no thread meanwhile. Uses Tokio's clock (`tokio::time::Instant`) so simulated time
    /// under madsim / paused-time tests never leaks real wall-clock jitter into deadlines
    /// (board 16200).
    async fn claim_async(
        &self,
        key: &Path,
        claim: Claim<C>,
        wait: Duration,
    ) -> Result<Claimed<C>, Errno> {
        #[cfg(not(feature = "shuttle"))]
        let mut deadline: Option<Option<tokio::time::Instant>> = None;
        loop {
            #[cfg(not(feature = "shuttle"))]
            let can_wait = match deadline {
                None => !wait.is_zero(),
                Some(None) => true,
                Some(Some(d)) => tokio::time::Instant::now() < d,
            };
            #[cfg(feature = "shuttle")]
            let can_wait = !wait.is_zero();
            let released = match self.try_claim(key, &claim, can_wait)? {
                Ok(claimed) => return Ok(claimed),
                Err(released) => released,
            };
            #[cfg(not(feature = "shuttle"))]
            let waited = {
                let d =
                    *deadline.get_or_insert_with(|| tokio::time::Instant::now().checked_add(wait));
                match d {
                    None => wait_unbounded(released, key, || self.describe_holder(key))
                        .await
                        .map(|()| Some(())),
                    Some(d) => {
                        let left = d.saturating_duration_since(tokio::time::Instant::now());
                        crate::caller::until_gone(within(left, released)).await
                    }
                }
            };
            #[cfg(feature = "shuttle")]
            let waited = crate::caller::until_gone(within(wait, released)).await;
            match waited {
                None => return Err(Errno::ECONNABORTED),
                Some(None) => return Err(Errno::EBUSY),
                Some(Some(())) => {}
            }
        }
    }
}

impl<C: ?Sized, S> Hold<C, S> {
    /// The key of the cell it holds.
    pub fn key(&self) -> &Path {
        &self.key
    }

    /// The cell in memory at its key, if it is.
    pub fn cell(&self) -> Option<Arc<S>> {
        self.table.cell(&self.key)
    }

    /// `cell` is the cell in memory at its key from now on, until it is closed ([`Hold::closed`]).
    /// `EBUSY`, and nothing changed, if one is there: what holds the cell brings one into memory only
    /// where it found none ([`Hold::cell`]), so that only another holder, which a claim past
    /// [`Rules::one_holder`] makes, puts one there first.
    ///
    /// It refuses rather than panics, which, under the table's lock, would poison every cell's
    /// entry, as under Shuttle it would abort the run (TASK-55).
    pub fn opened(&self, cell: Arc<S>) -> Result<(), Errno> {
        match self.table.inner.lock().unwrap().entries.get_mut(&self.key) {
            Some(entry) if entry.cell.is_none() => {
                entry.cell = Some(cell);
                Ok(())
            }
            // None without a holder: another let this one's go.
            _ => Err(Errno::EBUSY),
        }
    }

    /// The cell at its key, if one was in memory, is closed: the next to hold it finds none.
    pub fn closed(&self) {
        let cell = {
            let mut inner = self.table.inner.lock().unwrap();
            inner.entries.get_mut(&self.key).and_then(|entry| entry.cell.take())
        };
        // Without the lock: a cell may close as it is dropped.
        drop(cell);
    }

    /// Wakes those waiting on this key, to look again, as a wake for nothing does.
    #[cfg(any(test, feature = "testing"))]
    pub fn wake_waiters(&self) {
        self.table.inner.lock().unwrap().wake(&self.key);
    }
}

impl<C: ?Sized, S> Drop for Hold<C, S> {
    fn drop(&mut self) {
        // Those waiting to hold it may.
        self.table.release(&self.key);
    }
}

/// The shrink a connection's guest was asked to take, and where its answer goes; and the resize of
/// its cell under way, which the next waits for ([`Shrinking::resize`], TASK-79.41).
pub struct Shrinking {
    asked: Mutex<Option<(u64, futures::channel::oneshot::Sender<bool>)>>,
    resizing: futures::lock::Mutex<()>,
}

impl Shrinking {
    pub fn new() -> Self {
        Self { asked: Mutex::new(None), resizing: futures::lock::Mutex::new(()) }
    }

    /// The guest's answer to the shrink to `capacity`: whether it took it. An answer to a shrink
    /// no longer waited for goes nowhere.
    pub fn answered(&self, capacity: u64, took: bool) {
        let mut shrinking = self.asked.lock().unwrap();
        if shrinking.as_ref().is_some_and(|(asked, _)| *asked == capacity) {
            let (_, answer) = shrinking.take().unwrap();
            // Its asker gone: nothing to tell.
            let _ = answer.send(took);
        }
    }

    /// Stops waiting for the guest's answer, its connection gone: the shrink fails as unanswered
    /// (TASK-79.34).
    pub fn stop(&self) {
        let stopped = self.asked.lock().unwrap().take();
        drop(stopped);
    }

    /// Whether a shrink waits for the guest's answer.
    #[cfg(any(test, feature = "testing"))]
    pub fn awaited(&self) -> bool {
        self.asked.lock().unwrap().is_some()
    }

    /// Sets a held cell's capacity to `capacity` bytes: grows it and tells the guest via `tell`;
    /// or asks the guest to shrink, waiting `wait` at most for its answer (`ETIMEDOUT`) or until
    /// its call's caller gives up (`ECONNABORTED`, [`crate::caller::gone`]), holding no thread
    /// meanwhile. Never below what the cell holds (`ENOSPC`). Serialized per connection so a grow
    /// cannot race between a shrink's answer and its commit (TASK-79.41).
    pub async fn resize<F>(
        &self,
        capacity: u64,
        wait: Duration,
        current: impl Fn() -> Result<(u64, u64), Errno>,
        set: impl FnOnce(u64) -> F,
        tell: impl Fn(u64, bool) -> Result<(), Errno>,
    ) -> Result<(), Errno>
    where
        F: std::future::Future<Output = Result<(), Errno>>,
    {
        let _resizing = match rules().resizes_one_at_a_time {
            true => Some(self.resizing.lock().await),
            false => None,
        };
        let (now, held) = current()?;
        if capacity < held {
            return Err(Errno::ENOSPC);
        }
        if capacity >= now || !rules().guest_agrees {
            set(capacity).await?;
            return tell(capacity, false);
        }
        let mut asked = Asked { tell: &tell, current: &current, asked_at: now, settled: false };
        let mut waiting = Waiting::new(self, capacity);
        tell(capacity, true)?;
        // cladefs: a wait that changes nothing, which ends with its call's caller, whose call runs
        // to its end otherwise (board 5599): a shrink its caller gave up on stops waiting
        // (TASK-43.6), the guest told the capacity kept as `asked` goes.
        let took = {
            let answered = std::pin::pin!(within(wait, &mut waiting.answered));
            match futures::future::select(answered, std::pin::pin!(crate::caller::gone())).await {
                futures::future::Either::Left((took, _)) => Some(took),
                futures::future::Either::Right(((), _)) => None,
            }
        };
        drop(waiting);
        let Some(took) = took else {
            return Err(Errno::ECONNABORTED);
        };
        match took {
            Some(Ok(true)) => {
                set(capacity).await?;
                asked.settled = true;
                Ok(())
            }
            Some(Ok(false)) => {
                asked.settled = true;
                Err(Errno::ENOSPC)
            }
            // No answer in time, or its VM process gone without one.
            Some(Err(_)) | None => {
                log::warn!("cladefsd: no answer from the guest to a shrink to {capacity} bytes");
                Err(Errno::ETIMEDOUT)
            }
        }
    }
}

/// A shrink waiting for the guest's answer, in its connection's [`Shrinking`] until it stops
/// waiting, however it stops: answered, timed out, or its call dropped (TASK-43.6).
struct Waiting<'a> {
    shrinking: &'a Shrinking,
    answered: futures::channel::oneshot::Receiver<bool>,
}

impl<'a> Waiting<'a> {
    fn new(shrinking: &'a Shrinking, capacity: u64) -> Self {
        let (answer, answered) = futures::channel::oneshot::channel();
        *shrinking.asked.lock().unwrap() = Some((capacity, answer));
        Self { shrinking, answered }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut shrinking = self.shrinking.asked.lock().unwrap();
        // Unless a later shrink took its place.
        if shrinking.as_ref().is_some_and(|(_, answer)| answer.is_connected_to(&self.answered)) {
            shrinking.take();
        }
    }
}

/// A shrink the guest was asked to take, which, unless the cell took it or the guest refused it,
/// tells the guest the capacity the cell has as it is dropped, however it ends: unanswered in
/// time, its call dropped, or the cell's new capacity failing; so that the guest, having taken it
/// late, grows back (TASK-79.41). The capacity it has then, not the one it had as the guest was
/// asked: setting it may fail with it set, its commit made here and the wait for it to be off this
/// host failing (`LiveCell::set_capacity`), and a guest told the old one would write past it.
struct Asked<'a, T, C>
where
    T: Fn(u64, bool) -> Result<(), Errno>,
    C: Fn() -> Result<(u64, u64), Errno>,
{
    tell: &'a T,
    current: &'a C,
    asked_at: u64,
    settled: bool,
}

impl<T, C> Drop for Asked<'_, T, C>
where
    T: Fn(u64, bool) -> Result<(), Errno>,
    C: Fn() -> Result<(u64, u64), Errno>,
{
    fn drop(&mut self) {
        if !self.settled {
            // A cell that can't say, failed, serves its guest nothing at any capacity.
            let capacity = (self.current)().map_or(self.asked_at, |(now, _)| now);
            // Which fails, logged, once the guest is gone.
            let _ = (self.tell)(capacity, false);
        }
    }
}

/// The table under Shuttle: a VM's connection writing a cell, whose VM process goes; as it goes,
/// the VM restored from its snapshot opening the cell to write it; the daemon working on it, through
/// whoever writes it or holding it; and, for each time it is brought into memory, what closes it once
/// nobody holds it and all it has is uploaded ([`CellTable::close_once_unheld`]). Every interleaving
/// of them Shuttle's scheduler chooses (TASK-160.8). Waits are unbounded, so that a holder that never
/// wakes those waiting is a deadlock, which Shuttle reports, rather than a wait of `CLOSING_WAIT`.
/// Invariants: one holder at a time; the cell in memory once at a time; whoever holds it finds all
/// that was committed to it; and it is closed in the end, all of it uploaded. Each rule turned off
/// fails.
#[cfg(all(test, feature = "shuttle"))]
mod shuttle_tests {
    use super::*;
    use crate::shuttle_testing::{config, fails_with, runs};
    use shuttle::future::block_on;
    use shuttle::scheduler::{PctScheduler, RandomScheduler};
    use shuttle::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use shuttle::sync::mpsc;
    use shuttle::{Runner, thread};

    const KEY: &str = "/cell";

    /// A connection: going once its VM process is; and, if it writes the cell, the cell and its
    /// hold of it, let go as the last of the connection is dropped, as
    /// `cladefsd::server::Connection`'s are: wherever that is, but under the table's lock, which
    /// letting the hold go takes.
    struct Conn {
        going: AtomicBool,
        writing: std::sync::Mutex<Option<Working>>,
    }

    impl Conn {
        fn new() -> Arc<Self> {
            Arc::new(Conn { going: AtomicBool::new(false), writing: Default::default() })
        }
    }

    impl Writer for Conn {
        fn going(&self) -> bool {
            self.going.load(Ordering::SeqCst)
        }
    }

    impl Drop for Conn {
        fn drop(&mut self) {
            let writing = self.writing.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(Working { cell, hold }) = writing.take() else { return };
            drop(cell);
            // Gone, its hold not let go yet: what claims the cell meets a writer whose
            // connection is gone, and waits.
            if hold.hold.table.is_waited_for(Path::new(KEY)) {
                reached("a claim waited for a writer gone");
            }
            drop(hold);
        }
    }

    /// What a run counts: the cell in memory at once, and the most at once; its holders at once,
    /// and whether ever two; how many commits it took, how many of them the bucket has, and whether
    /// any was ever lost. Checked once the run is done: a task panicking unwinds through the holds
    /// it has, whose drops take Shuttle's locks, which fail in a failed run with panics that abort
    /// (TASK-55). Not Shuttle's atomics, whose every access the scheduler may switch threads at.
    #[derive(Default)]
    struct Counts {
        open: std::sync::atomic::AtomicUsize,
        most_open: std::sync::atomic::AtomicUsize,
        holders: std::sync::atomic::AtomicUsize,
        two_holders: std::sync::atomic::AtomicBool,
        committed: std::sync::atomic::AtomicU64,
        uploaded: std::sync::atomic::AtomicU64,
        lost: std::sync::atomic::AtomicBool,
        /// What closes the cell, each time it was brought into memory.
        closing: std::sync::Mutex<Vec<thread::JoinHandle<()>>>,
    }

    /// The cell in memory, brought there from the bucket: counted until it is closed, or dropped
    /// unclosed.
    struct ModelCell {
        counts: Arc<Counts>,
        commits: AtomicU64,
        closed: std::sync::atomic::AtomicBool,
    }

    impl ModelCell {
        fn open(counts: &Arc<Counts>) -> Arc<Self> {
            let others = counts.open.fetch_add(1, Ordering::SeqCst);
            counts.most_open.fetch_max(others + 1, Ordering::SeqCst);
            Arc::new(ModelCell {
                counts: counts.clone(),
                commits: counts.uploaded.load(Ordering::SeqCst).into(),
                closed: Default::default(),
            })
        }

        /// Commits to it, two steps, as another holder's commit at once would show.
        fn commit(&self) {
            let commits = self.commits.load(Ordering::SeqCst);
            self.commits.store(commits + 1, Ordering::SeqCst);
            self.counts.committed.fetch_add(1, Ordering::SeqCst);
        }

        /// Has all it holds by now uploaded, which holds nothing of it meanwhile.
        fn uploaded(&self) -> impl Future<Output = ()> + use<> {
            let (counts, commits) = (self.counts.clone(), self.commits.load(Ordering::SeqCst));
            async move {
                thread::yield_now();
                counts.uploaded.fetch_max(commits, Ordering::SeqCst);
            }
        }

        fn close(&self) {
            if !self.closed.swap(true, Ordering::SeqCst) {
                self.counts.open.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    impl Drop for ModelCell {
        fn drop(&mut self) {
            self.close();
        }
    }

    type Table = CellTable<Conn, ModelCell>;

    /// What the runs reached, of the ways through the table a test is to take
    /// ([`reaching`]): across runs, outside Shuttle's.
    static REACHED: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());

    fn reached(what: &'static str) {
        REACHED.lock().unwrap().insert(what);
    }

    /// Runs `runs`, checking they reached each of `ways`: schedules that never reach them would
    /// pass, testing nothing.
    fn reaching(ways: &[&'static str], runs: impl Fn()) {
        runs();
        let reached = REACHED.lock().unwrap();
        let missed: Vec<_> = ways.iter().filter(|way| !reached.contains(*way)).collect();
        assert!(missed.is_empty(), "no run reached {missed:?}, only {reached:?}");
    }

    /// A hold counted among the cell's holders, which none other may be, until dropped.
    struct Counted {
        counts: Arc<Counts>,
        hold: Hold<Conn, ModelCell>,
    }

    impl Counted {
        fn new(counts: &Arc<Counts>, hold: Hold<Conn, ModelCell>) -> Self {
            if counts.holders.fetch_add(1, Ordering::SeqCst) > 0 {
                counts.two_holders.store(true, Ordering::SeqCst);
            }
            Self { counts: counts.clone(), hold }
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.counts.holders.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// What works on the cell has: the cell, and the hold of it, which what works through a
    /// connection shares with it.
    #[derive(Clone)]
    struct Working {
        cell: Arc<ModelCell>,
        hold: Arc<Counted>,
    }

    /// The cell held, as `cladefsd::cells` has it: as it is in memory, or brought there, and what
    /// closes it started. Whoever holds it finds all that was committed to it.
    fn working(
        table: &'static Table,
        counts: &Arc<Counts>,
        hold: Hold<Conn, ModelCell>,
    ) -> Result<Working, Errno> {
        let hold = Counted::new(counts, hold);
        let cell = match hold.hold.cell() {
            Some(cell) => {
                reached("a cell was found in memory");
                cell
            }
            None => {
                let cell = ModelCell::open(counts);
                // Refused only where another holder brought it there first, past
                // `Rules::one_holder`: counted as it shows, rather than left to the refusal, which
                // the run would report in its place.
                hold.hold
                    .opened(cell.clone())
                    .inspect_err(|_| counts.two_holders.store(true, Ordering::SeqCst))?;
                if counts.committed.load(Ordering::SeqCst) > 0 {
                    reached("a cell closed was brought back");
                }
                let weak = Arc::downgrade(&cell);
                let closing = {
                    let counts = counts.clone();
                    thread::spawn(move || block_on(close_once_unheld(table, &counts, weak)))
                };
                counts.closing.lock().unwrap().push(closing);
                cell
            }
        };
        let committed = counts.committed.load(Ordering::SeqCst);
        if cell.commits.load(Ordering::SeqCst) < committed {
            counts.lost.store(true, Ordering::SeqCst);
        }
        Ok(Working { cell, hold: Arc::new(hold) })
    }

    /// What closes the cell, as `cladefsd::cells` starts it for each cell it brings into memory.
    async fn close_once_unheld(table: &Table, counts: &Arc<Counts>, cell: Weak<ModelCell>) {
        let looks = std::cell::Cell::new(0);
        let uploaded = |cell: Arc<ModelCell>| {
            looks.set(looks.get() + 1);
            if looks.get() > 1 {
                reached("a cell held while it uploaded stayed");
            }
            cell.uploaded()
        };
        let close = async |hold, cell: Arc<ModelCell>| {
            let hold = Counted::new(counts, hold);
            let uploaded = counts.uploaded.load(Ordering::SeqCst);
            if cell.commits.load(Ordering::SeqCst) > uploaded {
                counts.lost.store(true, Ordering::SeqCst);
            }
            cell.close();
            hold.hold.closed();
        };
        table.close_once_unheld(Path::new(KEY), cell, uploaded, close).await;
    }

    /// Opens the cell for `conn` to write, as a connection does (`cladefsd::server`), which has it
    /// from then on.
    fn write(table: &'static Table, counts: &Arc<Counts>, conn: &Arc<Conn>) -> Result<(), Errno> {
        let held = table.hold_to_write(Path::new(KEY), Arc::downgrade(conn), Duration::MAX);
        let working = working(table, counts, block_on(held)?)?;
        working.cell.commit();
        *conn.writing.lock().unwrap() = Some(working);
        Ok(())
    }

    /// The daemon's own work on the cell: through whoever writes it, sharing its hold, or holding
    /// it. `EBUSY` where its writer is opening it still, or went.
    fn work(table: &'static Table, counts: &Arc<Counts>) -> Result<(), Errno> {
        let holding = block_on(table.writer_or_hold_async(Path::new(KEY), Duration::MAX))?;
        let working = match holding {
            Holding::Writer(writer) => {
                let working = writer.writing.lock().unwrap().clone().ok_or(Errno::EBUSY)?;
                reached("the daemon worked through a writer");
                // Its writer may go, the work having its hold.
                drop(writer);
                working
            }
            Holding::Held(hold) => working(table, counts, hold)?,
        };
        working.cell.commit();
        Ok(())
    }

    /// Passes over `refused`, which only another holder's taking the cell from under this one
    /// makes: the run's check of the holders reports it.
    fn refused_by_another_holder_alone(table: &Table, counts: &Counts, tried: Result<(), Errno>) {
        if let Err(refused) = tried {
            let two = counts.two_holders.load(Ordering::SeqCst) || table.two_holders();
            assert!(two, "refused the cell: {refused:?}");
        }
    }

    /// The run.
    fn run() {
        let table: &'static Table = Box::leak(Box::new(CellTable::new()));
        let counts = Arc::new(Counts::default());
        let (going_tx, going) = mpsc::channel::<()>();

        // The VM's connection, whose VM process goes while it writes the cell.
        let first = {
            let counts = counts.clone();
            thread::spawn(move || {
                let conn = Conn::new();
                let wrote = write(table, &counts, &conn);
                refused_by_another_holder_alone(table, &counts, wrote);
                conn.going.store(true, Ordering::SeqCst);
                going_tx.send(()).unwrap();
                // The last of it, unless a claim of the cell has it as it meets it: it lets the
                // cell go then, outside the table's lock.
                drop(conn);
            })
        };
        // The VM restored from its snapshot, opening the cell as the first goes: it gets it
        // once the first lets it go.
        let second = {
            let counts = counts.clone();
            thread::spawn(move || {
                going.recv().unwrap();
                let conn = Conn::new();
                let wrote = write(table, &counts, &conn);
                refused_by_another_holder_alone(table, &counts, wrote);
                drop(conn);
            })
        };
        // The daemon's work on it, at any moment.
        let daemon = {
            let counts = counts.clone();
            thread::spawn(move || match work(table, &counts) {
                Ok(()) | Err(Errno::EBUSY) => {}
                Err(failed) => panic!("the daemon's work failed: {failed:?}"),
            })
        };
        for thread in [first, second, daemon] {
            thread.join().unwrap();
        }
        // Closed each time it was brought into memory, or this waits for ever.
        loop {
            let closing = counts.closing.lock().unwrap().pop();
            let Some(closing) = closing else { break };
            closing.join().unwrap();
        }
        let two = counts.two_holders.load(Ordering::SeqCst) || table.two_holders();
        assert!(!two, "two holders hold the cell at once");
        assert!(!counts.lost.load(Ordering::SeqCst), "a commit to the cell was lost");
        let most = counts.most_open.load(Ordering::SeqCst);
        assert!(most <= 1, "the cell is in memory twice at once: {most} at most");
        assert!(table.is_empty(), "the cell is held or in memory once all let it go");
        let committed = counts.committed.load(Ordering::SeqCst);
        assert_eq!(counts.uploaded.load(Ordering::SeqCst), committed, "not all was uploaded");
    }

    fn randomly() {
        Runner::new(RandomScheduler::new(runs(3000)), config()).run(run);
    }

    fn by_pct() {
        Runner::new(PctScheduler::new(3, runs(3000)), config()).run(run);
    }

    /// What runs reach.
    const WAYS: &[&str] = &[
        "a claim waited for a writer gone",
        "a cell was found in memory",
        "a cell closed was brought back",
        "a cell held while it uploaded stayed",
        "the daemon worked through a writer",
    ];

    #[test]
    fn writers_going_randomly() {
        set_rules(Rules::ALL);
        reaching(WAYS, randomly);
    }

    #[test]
    fn writers_going_by_pct() {
        set_rules(Rules::ALL);
        reaching(WAYS, by_pct);
    }

    /// Runs the schedules with `rules`, expecting one to fail with a panic saying `expected`.
    fn fails_without(rules: Rules, expected: &str) {
        set_rules(rules);
        fails_with(expected, randomly);
    }

    #[test]
    fn needs_one_holder() {
        fails_without(Rules { one_holder: false, ..Rules::ALL }, "two holders hold the cell");
    }

    /// The resize that let the cell go without waking those waiting for it (fixed by having it
    /// release through `release`): they waited `CLOSING_WAIT` out.
    #[test]
    fn needs_releases_to_wake() {
        fails_without(Rules { release_wakes: false, ..Rules::ALL }, "deadlock!");
    }

    /// A cell forgotten as its holder lets it go is brought back without what it hadn't uploaded.
    #[test]
    fn needs_cells_to_outlive_their_holders() {
        let rules = Rules { cells_outlive_holders: false, ..Rules::ALL };
        fails_without(rules, "a commit to the cell was lost");
    }

    /// A cell held, and let go again, since what closes it saw it uploaded, holds more than that.
    #[test]
    fn needs_cells_held_since_to_stay() {
        let rules = Rules { held_since_stays: false, ..Rules::ALL };
        fails_without(rules, "a commit to the cell was lost");
    }

    /// Resize request interleavings migrated from `cell_requests.rs` (TASK-79.34, TASK-79.41, board
    /// 11701), exercising `CellTable::resize_cell` and `Shrinking::resize` directly without wrapper
    /// traits.
    mod requests {
        use super::super::*;
        use crate::shuttle_testing::{config, fails_with, runs};
        use shuttle::future::block_on;
        use shuttle::scheduler::{PctScheduler, RandomScheduler};
        use shuttle::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
        use shuttle::sync::mpsc;
        use shuttle::{Runner, thread};
        use std::sync::Arc;

        const KEY: &str = "/cell";
        const CAPACITY: u64 = 8;
        const GUEST_HOLDS: u64 = 4;

        struct Model {
            capacity: AtomicU64,
            working: AtomicUsize,
            most_working: AtomicUsize,
        }

        impl Model {
            fn new() -> Arc<Self> {
                Arc::new(Model {
                    capacity: CAPACITY.into(),
                    working: 0.into(),
                    most_working: 0.into(),
                })
            }

            fn worked_on_one_at_a_time(&self) {
                let most = self.most_working.load(Ordering::SeqCst);
                assert!(most <= 1, "{most} work on the cell at once");
            }
        }

        type Table = CellTable<Conn, ()>;
        type ModelHold = Hold<Conn, ()>;

        /// What works on the cell, holding it, until it is dropped.
        struct Working {
            model: Arc<Model>,
            _hold: Option<ModelHold>,
        }

        impl Working {
            fn new(model: &Arc<Model>, hold: Option<ModelHold>) -> Self {
                let others = model.working.fetch_add(1, Ordering::SeqCst);
                model.most_working.fetch_max(others + 1, Ordering::SeqCst);
                Self { model: model.clone(), _hold: hold }
            }
        }

        impl Drop for Working {
            fn drop(&mut self) {
                self.model.working.fetch_sub(1, Ordering::SeqCst);
            }
        }

        struct ModelGuest {
            view: AtomicU64,
            asks: std::sync::Mutex<Option<mpsc::Sender<u64>>>,
        }

        impl ModelGuest {
            fn tell(&self, capacity: u64, ask: bool) -> Result<(), Errno> {
                if ask {
                    let asks = self.asks.lock().unwrap();
                    asks.as_ref().ok_or(Errno::EIO)?.send(capacity).map_err(|_| Errno::EIO)?;
                    return Ok(());
                }
                assert!(capacity >= GUEST_HOLDS, "the guest was shrunk without agreeing");
                self.view.store(capacity, Ordering::SeqCst);
                Ok(())
            }
        }

        struct Conn {
            model: Arc<Model>,
            guest: ModelGuest,
            shrinking: Shrinking,
            going: AtomicBool,
        }

        impl Conn {
            fn new(model: Arc<Model>, asks: Option<mpsc::Sender<u64>>) -> Arc<Self> {
                Arc::new(Conn {
                    model,
                    guest: ModelGuest { view: CAPACITY.into(), asks: asks.into() },
                    shrinking: Shrinking::new(),
                    going: false.into(),
                })
            }

            async fn resize(&self, capacity: u64) -> Result<(), Errno> {
                let model = &self.model;
                self.shrinking
                    .resize(
                        capacity,
                        Duration::MAX,
                        || Ok((model.capacity.load(Ordering::SeqCst), 1)),
                        |cap| async move {
                            thread::yield_now();
                            model.capacity.store(cap, Ordering::SeqCst);
                            Ok(())
                        },
                        |cap, ask| self.guest.tell(cap, ask),
                    )
                    .await
            }
        }

        impl Writer for Conn {
            fn going(&self) -> bool {
                self.going.load(Ordering::SeqCst)
            }
        }

        fn write(table: &Table, conn: &Arc<Conn>) -> Working {
            let held = table.hold_to_write(Path::new(KEY), Arc::downgrade(conn), Duration::MAX);
            Working::new(&conn.model, Some(block_on(held).unwrap()))
        }

        fn answer(conn: Arc<Conn>, asks: mpsc::Receiver<u64>) {
            while let Ok(capacity) = asks.recv() {
                let took = capacity >= GUEST_HOLDS;
                if took {
                    conn.guest.view.store(capacity, Ordering::SeqCst);
                }
                conn.shrinking.answered(capacity, took);
            }
        }

        async fn resize_through_table(
            table: &Table,
            key: &Path,
            capacity: u64,
            model: &Arc<Model>,
        ) -> Result<(), Errno> {
            table
                .resize_cell(
                    key,
                    Duration::MAX,
                    capacity,
                    |writer, cap| async move { writer.resize(cap).await },
                    async |hold| Ok(Working::new(model, hold)),
                    |working| Ok((working.model.capacity.load(Ordering::SeqCst), 1)),
                    async |working, cap| {
                        thread::yield_now();
                        working.model.capacity.store(cap, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await
        }

        fn run_with() {
            let key = Path::new(KEY);
            let table: &'static Table = Box::leak(Box::new(CellTable::new()));
            let model = Model::new();
            let (opened_tx, opened) = mpsc::channel::<()>();
            let (resized_tx, resized) = mpsc::channel::<()>();
            let (going_tx, going) = mpsc::channel::<()>();

            let first = {
                let model = model.clone();
                thread::spawn(move || {
                    let (asks_tx, asks) = mpsc::channel();
                    let conn = Conn::new(model.clone(), Some(asks_tx));
                    let writing = write(table, &conn);
                    let guest = {
                        let conn = conn.clone();
                        thread::spawn(move || answer(conn, asks))
                    };
                    opened_tx.send(()).unwrap();
                    resized.recv().unwrap();
                    model.worked_on_one_at_a_time();
                    let capacity = model.capacity.load(Ordering::SeqCst);
                    let view = conn.guest.view.load(Ordering::SeqCst);
                    assert_eq!(capacity, view, "the cell's capacity and its guest's view differ");
                    conn.going.store(true, Ordering::SeqCst);
                    going_tx.send(()).unwrap();
                    conn.guest.asks.lock().unwrap().take();
                    guest.join().unwrap();
                    drop(writing);
                })
            };

            let resizer = {
                let model = model.clone();
                thread::spawn(move || {
                    opened.recv().unwrap();
                    for (capacity, expected) in [(12, Ok(())), (6, Ok(())), (3, Err(Errno::ENOSPC))]
                    {
                        let resized = block_on(resize_through_table(table, key, capacity, &model));
                        model.worked_on_one_at_a_time();
                        assert_eq!(resized, expected, "resizing to {capacity}");
                    }
                    resized_tx.send(()).unwrap();
                })
            };

            let second = {
                let model = model.clone();
                thread::spawn(move || {
                    going.recv().unwrap();
                    drop(write(table, &Conn::new(model, None)));
                })
            };
            for thread in [first, resizer, second] {
                thread.join().unwrap();
            }
            model.worked_on_one_at_a_time();
            assert!(table.is_empty(), "the cell is held once all let it go");
        }

        fn resizes_at_once() {
            let key = Path::new(KEY);
            let table: &'static Table = Box::leak(Box::new(CellTable::new()));
            let model = Model::new();
            let (asks_tx, asks) = mpsc::channel();
            let conn = Conn::new(model.clone(), Some(asks_tx));
            let held = write(table, &conn);
            let guest = {
                let conn = conn.clone();
                thread::spawn(move || answer(conn, asks))
            };
            let resizers: Vec<_> = [12, 6]
                .into_iter()
                .map(|capacity| {
                    let model = model.clone();
                    thread::spawn(move || {
                        block_on(resize_through_table(table, key, capacity, &model))
                    })
                })
                .collect();
            for resizer in resizers {
                assert_eq!(resizer.join().unwrap(), Ok(()));
            }
            conn.guest.asks.lock().unwrap().take();
            guest.join().unwrap();
            let capacity = model.capacity.load(Ordering::SeqCst);
            let view = conn.guest.view.load(Ordering::SeqCst);
            assert_eq!(capacity, view, "the cell's capacity and its guest's view differ");
            drop(held);
        }

        #[test]
        fn resizes_at_once_agree_randomly() {
            *RULES.lock().unwrap() = Rules::ALL;
            Runner::new(RandomScheduler::new(runs(2000)), config()).run(resizes_at_once);
        }

        #[test]
        fn resizes_at_once_agree_by_pct() {
            *RULES.lock().unwrap() = Rules::ALL;
            Runner::new(PctScheduler::new(3, runs(2000)), config()).run(resizes_at_once);
        }

        #[test]
        fn needs_resizes_one_at_a_time() {
            *RULES.lock().unwrap() = Rules { resizes_one_at_a_time: false, ..Rules::ALL };
            fails_with("the cell's capacity and its guest's view differ", || {
                Runner::new(RandomScheduler::new(runs(2000)), config()).run(resizes_at_once);
            });
        }

        #[test]
        fn requests_race_opens_and_closes_randomly() {
            *RULES.lock().unwrap() = Rules::ALL;
            Runner::new(RandomScheduler::new(runs(2000)), config()).run(run_with);
        }

        #[test]
        fn requests_race_opens_and_closes_by_pct() {
            *RULES.lock().unwrap() = Rules::ALL;
            Runner::new(PctScheduler::new(3, runs(2000)), config()).run(run_with);
        }

        #[test]
        fn needs_resizes_through_the_holder() {
            *RULES.lock().unwrap() = Rules { through_holder: false, ..Rules::ALL };
            fails_with("work on the cell at once", || {
                Runner::new(RandomScheduler::new(runs(2000)), config()).run(run_with);
            });
        }

        #[test]
        fn needs_the_guest_to_agree() {
            *RULES.lock().unwrap() = Rules { guest_agrees: false, ..Rules::ALL };
            fails_with("shrunk without agreeing", || {
                Runner::new(RandomScheduler::new(runs(2000)), config()).run(run_with);
            });
        }

        #[test]
        fn needs_one_holder() {
            *RULES.lock().unwrap() = Rules { one_holder: false, ..Rules::ALL };
            fails_with("work on the cell at once", || {
                Runner::new(RandomScheduler::new(runs(2000)), config()).run(run_with);
            });
        }
    }
}

#[cfg(all(test, not(feature = "shuttle")))]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Connection(AtomicBool);

    impl Writer for Connection {
        fn going(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    fn connection(going: bool) -> Arc<Connection> {
        Arc::new(Connection(AtomicBool::new(going)))
    }

    /// Cells, each named.
    type Table = CellTable<Connection, &'static str>;

    /// Holds `key` for `connection` to write it, at once.
    fn write(
        table: &Table,
        key: &Path,
        connection: &Arc<Connection>,
    ) -> Result<Hold<Connection, &'static str>, Errno> {
        block_on(table.hold_to_write(key, Arc::downgrade(connection), Duration::ZERO))
    }

    /// One waiting for a cell a going holder never lets go gives up once its wait is over.
    #[test]
    fn waits_for_cells_never_let_go_end() {
        let table = Table::new();
        let (going, next) = (connection(true), connection(false));
        let key = Path::new("cell");
        let _held = write(&table, key, &going).unwrap();
        let wait = Duration::from_millis(10);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let held = runtime.block_on(table.hold_to_write(key, Arc::downgrade(&next), wait));
        assert_eq!(held.err(), Some(Errno::EBUSY));
        let held = runtime.block_on(table.writer_or_hold_async(key, wait));
        assert_eq!(held.err(), Some(Errno::EBUSY));
        assert_eq!(table.hold(key, Some(wait)).err(), Some(Errno::EBUSY));
    }

    /// Board 16200, review 702 #4362: waits for a hold track their deadlines with Tokio's clock, so
    /// that simulated time advances them, and a wake for nothing doesn't start them anew.
    #[cfg(not(madsim))]
    #[test]
    fn waits_follow_tokio_time_across_spurious_wakes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let table = Table::new();
            let going = connection(true);
            let key = Path::new("cell");
            let held =
                table.hold_to_write(key, Arc::downgrade(&going), Duration::ZERO).await.unwrap();
            let wait = Duration::from_secs(10);
            let start = tokio::time::Instant::now();
            let waiter_table = table.clone();
            let waiting = tokio::spawn(async move { waiter_table.hold_async(key, wait).await });
            tokio::task::yield_now().await;
            // Six simulated seconds, and a wake for nothing: four seconds are left, not ten.
            tokio::time::advance(Duration::from_secs(6)).await;
            held.wake_waiters();
            tokio::task::yield_now().await;
            assert!(!waiting.is_finished(), "gave up with 4 s left");
            tokio::time::advance(Duration::from_secs(4) + Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
            assert!(waiting.is_finished(), "still waits past its 10 s");
            assert_eq!(waiting.await.unwrap().err(), Some(Errno::EBUSY));
            assert!(start.elapsed() < Duration::from_secs(11), "waited {:?}", start.elapsed());
        });
    }

    /// TASK-79.34: a cell whose holder is going, its VM process gone, is the daemon's neither to
    /// work on through its holder, nor here, until it lets it go: `EBUSY`.
    #[test]
    fn cells_of_going_holders_are_busy() {
        let table = Table::new();
        let going = connection(true);
        let key = Path::new("cell");
        let held = write(&table, key, &going).unwrap();
        assert_eq!(table.writer_or_hold(key).err(), Some(Errno::EBUSY));
        drop(held);
        assert!(matches!(table.writer_or_hold(key), Ok(Holding::Held(_))));
    }

    /// A cell a connection not going writes is its: the daemon works through it, and no other
    /// holds it, but fails at once with `EBUSY`.
    #[test]
    fn cells_writers_write_are_theirs() {
        let table = Table::new();
        let (writer, next) = (connection(false), connection(false));
        let key = Path::new("cell");
        let _held = write(&table, key, &writer).unwrap();
        let through = table.writer_or_hold(key);
        assert!(matches!(through, Ok(Holding::Writer(found)) if Arc::ptr_eq(&found, &writer)));
        assert_eq!(write(&table, key, &next).err(), Some(Errno::EBUSY));
        assert_eq!(table.hold(key, None).err(), Some(Errno::EBUSY));
    }

    /// TASK-92.5: a cell let go wakes those waiting to hold it, whose wait goes with it: those
    /// waiting for another cell wait on.
    #[test]
    fn releases_wake_those_waiting_for_their_cell() {
        let table = Table::new();
        let going = connection(true);
        let (first, second) = (Path::new("first"), Path::new("second"));
        let first_held = write(&table, first, &going).unwrap();
        let _second_held = write(&table, second, &going).unwrap();
        let (ours, theirs) = (connection(false), connection(false));
        let wait = Duration::from_secs(60);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let ours_held = runtime.block_on(async {
            let mut holding_first =
                std::pin::pin!(table.hold_to_write(first, Arc::downgrade(&ours), wait));
            let mut holding_second =
                std::pin::pin!(table.hold_to_write(second, Arc::downgrade(&theirs), wait));
            assert!(futures::poll!(&mut holding_first).is_pending());
            assert!(futures::poll!(&mut holding_second).is_pending());
            assert_eq!(table.inner.lock().unwrap().waiting.len(), 2);
            drop(first_held);
            assert_eq!(table.inner.lock().unwrap().waiting.len(), 1);
            let held = holding_first.await.unwrap();
            assert!(futures::poll!(&mut holding_second).is_pending());
            held
        });
        assert!(Arc::ptr_eq(&table.writer(first).unwrap(), &ours));
        drop(ours_held);
    }

    /// The cells connections write are counted, not the daemon's, nor those of connections gone.
    #[test]
    fn cells_writers_write_are_counted() {
        let table = Table::new();
        let (first, second) = (connection(false), connection(false));
        let _first = write(&table, Path::new("first"), &first).unwrap();
        let _second = write(&table, Path::new("second"), &second).unwrap();
        let _daemons = table.hold(Path::new("daemon's"), None).unwrap();
        assert_eq!(table.writers(), 2);
        drop(second);
        assert_eq!(table.writers(), 1);
    }

    /// A cell in memory is there for each that holds it after, a writer, the daemon, the mount,
    /// until one closes it; one brought there beside it is refused, and changes nothing.
    #[test]
    fn cells_in_memory_outlive_their_holders() {
        let table = Table::new();
        let key = Path::new("cell");
        let cell = Arc::new("cell");
        let finds = |hold: &Hold<Connection, &'static str>| {
            assert!(hold.cell().is_some_and(|found| Arc::ptr_eq(&found, &cell)));
            assert_eq!(hold.opened(Arc::new("another")), Err(Errno::EBUSY));
        };
        let held = write(&table, key, &connection(false)).unwrap();
        assert_eq!(held.cell(), None);
        held.opened(cell.clone()).unwrap();
        finds(&held);
        drop(held);
        finds(&table.hold(key, None).unwrap());
        finds(&block_on(table.hold_mounted(key, Duration::ZERO)).unwrap());
        assert_eq!(table.cells().len(), 1);
        let held = write(&table, key, &connection(false)).unwrap();
        finds(&held);
        held.closed();
        assert_eq!(held.cell(), None);
        drop(held);
        assert!(table.is_empty());
    }

    /// What closes a cell nobody holds waits for its holder, and for all it has to be uploaded,
    /// anew each time it was held meanwhile, and never for a cell another closed.
    #[test]
    fn cells_are_closed_once_nobody_held_them_since_they_were_uploaded() {
        let table = Table::new();
        let key = Path::new("cell");
        let held = table.hold(key, None).unwrap();
        let cell = Arc::new("cell");
        held.opened(cell.clone()).unwrap();
        let (looked, uploaded) = (AtomicUsize::new(0), Event::new());
        let uploads = |_: Arc<&'static str>| {
            looked.fetch_add(1, Ordering::Relaxed);
            let uploaded = uploaded.listen();
            async move { uploaded.await }
        };
        let close = async |hold: Hold<Connection, &'static str>, _| hold.closed();
        let weak = Arc::downgrade(&cell);
        let mut closing = Box::pin(table.close_once_unheld(key, weak.clone(), uploads, close));
        block_on(async {
            assert!(futures::poll!(&mut closing).is_pending());
            assert_eq!(looked.load(Ordering::Relaxed), 0, "looked at a cell held");
            drop(held);
            assert!(futures::poll!(&mut closing).is_pending());
            assert_eq!(looked.load(Ordering::Relaxed), 1);
            // Held, and let go again, before it was uploaded: what it has then is waited for.
            drop(table.hold(key, None).unwrap());
            uploaded.notify(usize::MAX);
            assert!(futures::poll!(&mut closing).is_pending());
            assert_eq!(looked.load(Ordering::Relaxed), 2, "closed a cell held since");
            uploaded.notify(usize::MAX);
            assert!(futures::poll!(&mut closing).is_ready());
            assert!(table.is_empty());
            // Another's in its place, which it leaves alone.
            let held = table.hold(key, None).unwrap();
            held.opened(Arc::new("another")).unwrap();
            drop(held);
            let mut closing = Box::pin(table.close_once_unheld(key, weak, uploads, close));
            assert!(futures::poll!(&mut closing).is_ready());
            assert!(table.cell(key).is_some());
        });
    }

    /// TASK-475.3: a cell the mount has attached is its alone: a writer, the daemon, and the
    /// daemon working through a writer each fail at once with `EBUSY`, however long they would
    /// wait; let go, a writer holds it. Nor does the mount attach one a writer writes.
    #[test]
    fn cells_mounted_are_the_mounts_alone() {
        let table = Table::new();
        let key = Path::new("cell");
        let held = block_on(table.hold_mounted(key, Duration::ZERO)).unwrap();
        let writer = connection(false);
        let wait = Duration::from_secs(60);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let started = Instant::now();
        let written = runtime.block_on(table.hold_to_write(key, Arc::downgrade(&writer), wait));
        assert_eq!(written.err(), Some(Errno::EBUSY));
        assert_eq!(table.hold(key, Some(wait)).err(), Some(Errno::EBUSY));
        assert_eq!(table.writer_or_hold(key).err(), Some(Errno::EBUSY));
        assert_eq!(runtime.block_on(table.hold_mounted(key, wait)).err(), Some(Errno::EBUSY));
        assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
        drop(held);
        let _written = write(&table, key, &writer).unwrap();
        assert_eq!(block_on(table.hold_mounted(key, Duration::ZERO)).err(), Some(Errno::EBUSY));
    }

    /// TASK-79.41: a shrink its guest leaves unanswered tells the guest the cell's capacity as it
    /// stays, as an answer coming after, the guest having taken the shrink, shrinks nothing.
    #[test]
    fn shrinks_unanswered_tell_the_guest_the_capacity_kept() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let told = std::sync::Mutex::new(Vec::new());
        let shrinking = Shrinking::new();
        let wait = Duration::from_millis(10);
        let resized = runtime.block_on(shrinking.resize(
            6,
            wait,
            || Ok((8, 1)),
            |_| async { panic!("the guest never took the shrink") },
            |capacity, ask| {
                told.lock().unwrap().push((capacity, ask));
                Ok(())
            },
        ));
        assert_eq!(resized, Err(Errno::ETIMEDOUT));
        assert_eq!(*told.lock().unwrap(), [(6, true), (8, false)]);
    }

    /// A shrink that fails, or is given up on, once the cell has the capacity, as one waiting to be
    /// off its host does, tells its guest that capacity, not the one the cell had.
    #[test]
    fn shrinks_failing_once_set_tell_the_guest_the_capacity_set() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        for given_up in [false, true] {
            let (told, has) = (std::sync::Mutex::new(Vec::new()), std::cell::Cell::new(8));
            let shrinking = Shrinking::new();
            let resizing = shrinking.resize(
                6,
                Duration::from_secs(60),
                || Ok((has.get(), 1)),
                |capacity| {
                    has.set(capacity);
                    async move {
                        if given_up {
                            std::future::pending::<()>().await;
                        }
                        Err(Errno::EAGAIN)
                    }
                },
                |capacity, ask| {
                    told.lock().unwrap().push((capacity, ask));
                    if ask {
                        shrinking.answered(capacity, true);
                    }
                    Ok(())
                },
            );
            let resized = runtime.block_on(async {
                tokio::time::timeout(Duration::from_millis(10), resizing).await.ok()
            });
            assert_eq!(resized, (!given_up).then_some(Err(Errno::EAGAIN)));
            assert_eq!(*told.lock().unwrap(), [(6, true), (6, false)], "given up: {given_up}");
        }
    }

    /// board 14867: a control call waiting in `hold_async` (including unbounded `VERSION_WAIT`)
    /// stops waiting with `ECONNABORTED` as soon as its caller gives up instead of parking forever.
    #[test]
    fn hold_async_cancels_when_caller_gives_up() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let table = Table::new();
        let key = Path::new("cell");
        let _held = table.hold(key, None).unwrap();
        let (done_tx, done_rx) = futures::channel::oneshot::channel();
        runtime.block_on(async {
            let waiting = table.clone();
            let call = crate::caller::detached(async move {
                let res = waiting.hold_async(key, Duration::MAX).await.map(|_| ());
                let _ = done_tx.send(res);
            });
            tokio::task::yield_now().await;
            drop(call);
            let outcome = tokio::time::timeout(Duration::from_secs(2), done_rx)
                .await
                .expect("hold_async did not cancel after caller dropped")
                .unwrap();
            assert_eq!(outcome, Err(Errno::ECONNABORTED));
        });
    }
}
