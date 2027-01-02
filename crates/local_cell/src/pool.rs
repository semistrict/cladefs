// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the threads every cell of the process does its background work on (board 2944): one
//! pool for the process, however many cells it holds, of [`threads`] at most, each started as work
//! first finds none free and kept for the process's life, taking jobs from one queue.
//!
//! Before it, each cell started a thread of its own for each piece of its work, its framer's, its
//! syncer's, its opener's, and threads of their own for a framing's parts and a flush's syncs:
//! thousands of open cells started and ended threads at every commit, and nothing bounded how
//! many ran. tokio's blocking pool bounds them no better: its threads idle 10 s before they go, and
//! hundreds of guests committing at once kept 112 of them
//! (`hundreds_of_writers_flush_on_threads_they_share`, board 744).
//!
//! What the pool runs never waits for a job queued behind it, so that a pool all of whose threads
//! are busy only delays work, never deadlocks: a cell's job ([`spawn_turns`]) that waits for another,
//! or for its disk, ends its turn, and its thread runs others until its next, so that cells whose
//! disk fails hold none of what a healthy one's cells need (board 19668); within a turn it waits only
//! for the cell's lock, which none holds across a wait; and what a job does on threads beside its own
//! ([`help`]) it does on its own thread too, on as many others as are free then, never waiting for
//! one to be.
//!
//! Under madsim, which runs one thread, none: a cell's job is a simulated task, and the caller
//! does what it would have had help with (doc-24). Under Shuttle, the pool's threads are Shuttle's,
//! each execution's pool its own, and a thread with nothing queued ends rather than waits, as one
//! waiting at an execution's end would be left behind it.

#[cfg(not(madsim))]
use crate::sync::{Condvar, Mutex, MutexGuard, thread};
#[cfg(not(madsim))]
use std::collections::VecDeque;
#[cfg(not(madsim))]
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
#[cfg(not(madsim))]
use std::sync::Arc;
#[cfg(not(madsim))]
use std::time::Instant;

/// How many threads the pool has of those that wait on the disk, as its framers do.
const WAITING: usize = 15;

/// How many threads the pool has at most: [`WAITING`], and one for each of the host's CPUs, for the
/// framings' packing, which wants them. A cell's job queued past them waits for one to be done. Not
/// measured yet against a bound of another size (board 2944's benches).
pub fn threads() -> usize {
    // The process's CPUs, the hardware's: the same for every simulated host.
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THREADS.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, |cpus| cpus.get());
        WAITING + cpus
    })
}

/// What the pool's threads are named, which a trace of the host's syncs tells from the threads that
/// queued their jobs (TASK-369).
pub const NAME: &str = "store pool";

/// What a job run in turns ([`spawn_turns`]) says at the end of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Turn {
    /// To be run again, [`BETWEEN_TURNS`] later, its thread another job's meanwhile: what it waits
    /// for is another job's, or the host's.
    Again,
    Done,
}

/// How long a job waits between its turns (board 15015).
const BETWEEN_TURNS: std::time::Duration = std::time::Duration::from_millis(50);

/// How long an idle pool thread waits after finishing work before running the optional allocator
/// maintenance hook (e.g. `mi_collect(true)` so parked threads do not pin retired pages in their
/// per-thread heaps indefinitely).
#[cfg(not(madsim))]
const IDLE_COLLECT_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

// Process-wide hook for idle worker threads to release per-thread allocator caches: no host's state.
#[cfg(not(madsim))]
static IDLE_THREAD_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Registers a process-wide callback invoked by background pool threads once after they become
/// idle (e.g. `mi_collect(true)` on musl so parked threads return freed pages to the OS).
pub fn set_idle_thread_hook(hook: fn()) {
    #[cfg(not(madsim))]
    let _ = IDLE_THREAD_HOOK.set(hook); // Idempotent: first registration wins for the process.
    #[cfg(madsim)]
    let _ = hook;
}

/// Runs `turn` on the pool's threads, once one is free, until it is done; or returns `false`, if the
/// pool has none and the host refuses it one, as a thread of its own was refused before: for work
/// that must be done, which the caller then does itself (TASK-79.80). Never refused to a job of the
/// pool's, on a thread of it.
///
/// Under madsim, `turn` runs in a task of the simulated host's, which the simulation runs at a later
/// turn, as it chooses: so the cell's waits for this work find it pending, and await it, as they do
/// for the pool's built normally, rather than finding it done, as when it ran on the caller's thread
/// (doc-24). Between turns the simulation's time goes on, and its other tasks, which `turn` may wait
/// for: a job waiting within a turn would stop them all.
pub(crate) fn spawn_turns(turn: impl FnMut() -> Turn + Send + 'static) -> bool {
    #[cfg(madsim)]
    {
        let mut turn = turn;
        drop(tokio::spawn(async move {
            while host_fs::blocking_async(&mut turn).await == Turn::Again {
                tokio::time::sleep(BETWEEN_TURNS).await;
            }
        }));
        true
    }
    #[cfg(not(madsim))]
    {
        pool().spawn_turns(turn)
    }
}

/// Runs `mine` on the calling thread, and `work` beside it on as many as `most` of the pool's
/// threads, those free now or that it may start: what `mine` returned, and what each of theirs
/// did, once each has. One not begun once `mine` returns is let go, never run: so the caller never
/// waits for a thread busy with another job, and a job of the pool's may call this. A panic of
/// theirs is the caller's, once each is done.
pub(crate) fn help<M, R: Send + 'static>(
    most: usize,
    work: &(dyn Fn() -> R + Sync),
    mine: impl FnOnce() -> M,
) -> (M, Vec<R>) {
    #[cfg(madsim)]
    {
        let _ = (most, work);
        (mine(), Vec::new())
    }
    #[cfg(not(madsim))]
    {
        let call = Arc::new(Call { slots: Mutex::new(Vec::new()), done: Condvar::new() });
        let work: *const (dyn Fn() -> R + Sync + '_) = work;
        // SAFETY: a helper runs `work` only while its slot says it runs, and this returns, or
        // unwinds, only once no slot does (`Helping`'s `finish` and drop): `work` outlives each
        // use.
        let work = Work(unsafe {
            std::mem::transmute::<
                *const (dyn Fn() -> R + Sync + '_),
                *const (dyn Fn() -> R + Sync + 'static),
            >(work)
        });
        let helping = Helping(call.clone());
        {
            let pool = pool();
            let mut state = pool.state.lock().unwrap();
            let mut slots = call.slots.lock().unwrap();
            while slots.len() < most && pool.place(&mut state, false) {
                let (index, call, work) = (slots.len(), call.clone(), Work(work.0));
                slots.push(Slot::Offered);
                state.queue.push_back(Box::new(move || {
                    call.run(index, &work);
                    Turn::Done
                }));
            }
        }
        let mine = mine();
        (mine, helping.finish())
    }
}

/// A job queued, which runs in turns.
#[cfg(not(madsim))]
type Job = Box<dyn FnMut() -> Turn + Send>;

#[cfg(not(madsim))]
struct Pool {
    state: Mutex<State>,
    /// Wakes a thread waiting for a job.
    ready: Condvar,
}

#[cfg(not(madsim))]
struct State {
    queue: VecDeque<Job>,
    /// Jobs between their turns, and when each is to be queued for its next: in that order.
    parked: VecDeque<(Instant, Job)>,
    /// Those started, running.
    threads: usize,
    /// Those of them waiting for a job, each to take the next queued once woken.
    idle: usize,
}

#[cfg(not(madsim))]
impl State {
    const EMPTY: Self =
        Self { queue: VecDeque::new(), parked: VecDeque::new(), threads: 0, idle: 0 };

    /// Has `job`, its turn over, run again later: under Shuttle, which has no time, behind the jobs
    /// queued.
    fn park(&mut self, job: Job) {
        match cfg!(feature = "shuttle") {
            true => self.queue.push_back(job),
            false => self.parked.push_back((Instant::now() + BETWEEN_TURNS, job)),
        }
    }

    /// Queues the first job parked, if it is time for its next turn: behind those queued, so that
    /// jobs trying again never keep others waiting. Returns how long until it is, if it isn't yet.
    fn unpark(&mut self) -> Option<std::time::Duration> {
        let (due, _) = self.parked.front()?;
        let left = due.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            return Some(left);
        }
        self.queue.extend(self.parked.pop_front().map(|(_, job)| job));
        None
    }
}

/// The process's pool; with the `shuttle` feature, each Shuttle execution's own, so that its
/// threads are of its own schedule alone (as `durability::helping`'s count is, TASK-221).
#[cfg(not(madsim))]
fn pool() -> &'static Pool {
    #[cfg(not(feature = "shuttle"))]
    {
        // The process's worker threads; under madsim the caller does the work and none start.
        static POOL: Pool = Pool { state: Mutex::new(State::EMPTY), ready: Condvar::new() };
        &POOL
    }
    #[cfg(feature = "shuttle")]
    {
        shuttle::lazy_static! {
            static ref POOL: Pool = Pool {
                state: Mutex::new(State::EMPTY),
                ready: Condvar::new(),
            };
        }
        &POOL
    }
}

#[cfg(not(madsim))]
impl Pool {
    /// [`spawn_turns`], on this pool.
    fn spawn_turns(&'static self, turn: impl FnMut() -> Turn + Send + 'static) -> bool {
        let mut state = self.state.lock().unwrap();
        if !self.place(&mut state, true) {
            drop(state);
            log::warn!("extent store: running on the caller's thread, the host refusing one");
            return false;
        }
        state.queue.push_back(Box::new(turn));
        true
    }

    /// Whether a job queued now, after those queued, is taken at once: by a thread waiting and not
    /// yet woken for one queued before it, woken now; or by one started for it, if there are fewer
    /// than [`threads`] and the host gives one. Or, `waiting`, once a thread busy now is done.
    fn place(&'static self, state: &mut State, waiting: bool) -> bool {
        if state.queue.len() < state.idle {
            self.ready.notify_one();
            return true;
        }
        if state.threads < threads() {
            match thread::Builder::new().name(NAME.into()).spawn(move || self.take_jobs()) {
                Ok(_) => {
                    state.threads += 1;
                    return true;
                }
                Err(error) => {
                    log::warn!("extent store: the pool's threads stay {}: {error}", state.threads);
                }
            }
        }
        waiting && state.threads > 0
    }

    /// A thread of the pool's: takes the jobs queued, one after another, waiting for one while none
    /// is; under Shuttle, ending then. While any is parked, a thread waits for its time, unless as
    /// many as the pool may have run jobs, each of which looks as its job's turn is over.
    ///
    /// A job's panic ends the job, not the thread, for which the host may give no other: the jobs of
    /// other cells, queued and parked, would wait for good. Under Shuttle it fails the test.
    fn take_jobs(&'static self) {
        let mut state = self.state.lock().unwrap();
        let mut idle_since: Option<Instant> = None;
        loop {
            let next_due = state.unpark();
            if let Some(mut job) = state.queue.pop_front() {
                if !state.parked.is_empty() {
                    // This one waits for their time no more.
                    self.place(&mut state, false);
                }
                drop(state);
                let again = match catch_unwind(AssertUnwindSafe(&mut job)) {
                    Ok(Turn::Again) => Some(job),
                    // Dropped holding no lock: it may be the last to hold its cell's.
                    Ok(Turn::Done) => {
                        drop(job);
                        None
                    }
                    Err(panic) if cfg!(feature = "shuttle") => resume_unwind(panic),
                    // Said by the panic's hook.
                    Err(_) => {
                        drop(job);
                        None
                    }
                };
                #[cfg(feature = "shuttle")]
                if again.is_some() {
                    // What it waits for is another thread's (board 14753).
                    thread::yield_now();
                }
                idle_since = IDLE_THREAD_HOOK.get().map(|_| Instant::now());
                state = self.state.lock().unwrap();
                if let Some(job) = again {
                    state.park(job);
                }
                continue;
            }
            // One fewer as the lock that says none is queued is held still: a job queued after
            // counts on the others alone.
            if cfg!(feature = "shuttle") {
                state.threads -= 1;
                return;
            }
            let collect_left =
                idle_since.map(|since| IDLE_COLLECT_DELAY.saturating_sub(since.elapsed()));
            if collect_left == Some(std::time::Duration::ZERO)
                && let Some(&hook) = IDLE_THREAD_HOOK.get()
            {
                idle_since = None;
                drop(state);
                hook();
                state = self.state.lock().unwrap();
                continue;
            }
            state.idle += 1;
            let wait_for = match (next_due, collect_left) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            state = match wait_for {
                Some(dur) => self.ready.wait_timeout(state, dur).unwrap().0,
                None => self.ready.wait(state).unwrap(),
            };
            state.idle -= 1;
        }
    }
}

/// A [`help`]'s call: what each helper offered did.
#[cfg(not(madsim))]
struct Call<R> {
    slots: Mutex<Vec<Slot<R>>>,
    /// Said as a helper is done.
    done: Condvar,
}

#[cfg(not(madsim))]
enum Slot<R> {
    /// Queued, not begun.
    Offered,
    Running,
    Done(std::thread::Result<R>),
    /// Let go, as its caller's own run ended before it began.
    LetGo,
}

/// What a helper runs, its caller's.
#[cfg(not(madsim))]
struct Work<R>(*const (dyn Fn() -> R + Sync + 'static));

// SAFETY: what it points to is `Sync`, and used only while its caller waits (`help`).
#[cfg(not(madsim))]
unsafe impl<R> Send for Work<R> {}

#[cfg(not(madsim))]
impl<R> Call<R> {
    /// Helper `index`'s run of `work`, unless it was let go.
    fn run(&self, index: usize, work: &Work<R>) {
        {
            let mut slots = self.slots.lock().unwrap();
            // Let go, or taken out by its caller's return, which let it go.
            if !matches!(slots.get(index), Some(Slot::Offered)) {
                return;
            }
            slots[index] = Slot::Running;
        }
        // SAFETY: running, as its slot says, which its caller waits for (`help`).
        let done = catch_unwind(AssertUnwindSafe(|| unsafe { (*work.0)() }));
        self.slots.lock().unwrap()[index] = Slot::Done(done);
        self.done.notify_all();
    }
}

/// A [`help`]'s helpers, offered: waited for as it returns, or unwinds.
#[cfg(not(madsim))]
struct Helping<R>(Arc<Call<R>>);

#[cfg(not(madsim))]
impl<R> Helping<R> {
    /// What the helpers that ran returned, in their order, once each has; those not begun let go.
    fn finish(self) -> Vec<R> {
        let done = std::mem::take(&mut *self.wait());
        let mut returned = Vec::with_capacity(done.len());
        for slot in done {
            match slot {
                Slot::Done(Ok(value)) => returned.push(value),
                Slot::Done(Err(panic)) => resume_unwind(panic),
                Slot::LetGo => {}
                Slot::Offered | Slot::Running => unreachable!("a helper not waited for"),
            }
        }
        returned
    }

    /// Lets go of the helpers not begun, and waits for those running.
    fn wait(&self) -> MutexGuard<'_, Vec<Slot<R>>> {
        let mut slots = self.0.slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for slot in slots.iter_mut() {
            if matches!(slot, Slot::Offered) {
                *slot = Slot::LetGo;
            }
        }
        while slots.iter().any(|slot| matches!(slot, Slot::Running)) {
            slots = self.0.done.wait(slots).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        slots
    }
}

#[cfg(not(madsim))]
impl<R> Drop for Helping<R> {
    fn drop(&mut self) {
        drop(self.wait());
    }
}

#[cfg(all(test, not(madsim), not(feature = "shuttle")))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Helpers run beside the caller, each what it was given, and no more than were asked for: the
    /// caller's own run first.
    #[test]
    fn helpers_run_beside_their_caller() {
        let runs = AtomicUsize::new(0);
        let work = || runs.fetch_add(1, Ordering::Relaxed);
        let (mine, theirs) = help(3, &work, || "mine");
        assert_eq!(mine, "mine");
        assert!(theirs.len() <= 3, "{theirs:?}");
        assert_eq!(runs.load(Ordering::Relaxed), theirs.len());
    }

    /// A pool all of whose threads are busy leaves its caller to do the work alone, at once: it
    /// waits for none of them.
    #[test]
    fn a_busy_pool_leaves_its_caller_to_do_the_work() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Arc::new(std::sync::Mutex::new(released));
        let started = Arc::new(std::sync::Barrier::new(threads() + 1));
        for _ in 0..threads() {
            let (released, started) = (released.clone(), started.clone());
            assert!(spawn_turns(move || {
                started.wait();
                let _ = released.lock().unwrap().recv();
                Turn::Done
            }));
        }
        started.wait();
        let runs = AtomicUsize::new(0);
        let work = || runs.fetch_add(1, Ordering::Relaxed);
        let (mine, theirs) = help(2, &work, || "mine");
        assert_eq!((mine, theirs.len(), runs.load(Ordering::Relaxed)), ("mine", 0, 0));
        drop(release);
    }

    /// A helper's panic is its caller's, once its other helpers are done.
    #[test]
    fn a_helpers_panic_is_its_callers() {
        let (begun, beginning) = std::sync::mpsc::channel();
        let work = || {
            begun.send(()).unwrap();
            panic!("a helper's")
        };
        let caught =
            catch_unwind(AssertUnwindSafe(|| help(1, &work, || beginning.recv().unwrap())));
        let panic = caught.expect_err("the helper's panic, the caller's");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"a helper's"));
    }

    /// The pool's threads are [`threads`] at most however many jobs are queued at once, which each
    /// run once; and stay for the jobs after.
    #[test]
    fn jobs_beyond_its_threads_wait_for_one() {
        let jobs = 4 * threads();
        let (done, finished) = std::sync::mpsc::channel();
        for job in 0..jobs {
            let done = done.clone();
            assert!(spawn_turns(move || {
                std::thread::sleep(std::time::Duration::from_millis(1));
                done.send(job).unwrap();
                Turn::Done
            }));
        }
        let mut ran: Vec<_> = (0..jobs).map(|_| finished.recv().unwrap()).collect();
        ran.sort();
        assert_eq!(ran, (0..jobs).collect::<Vec<_>>());
        let state = pool().state.lock().unwrap();
        assert!(state.threads <= threads(), "{} threads", state.threads);
        assert!(state.threads > 0);
    }
    /// A job's panic leaves its thread to the jobs after it, for which the host may give no other
    /// (board 19668): the same one, of a pool that may start none.
    #[test]
    fn a_jobs_panic_leaves_its_thread() {
        let pool: &Pool =
            Box::leak(Box::new(Pool { state: Mutex::new(State::EMPTY), ready: Condvar::new() }));
        // As if the others were started, and busy for good.
        pool.state.lock().unwrap().threads = threads() - 1;
        let (ran, running) = std::sync::mpsc::channel();
        let run_on = |panics: bool| {
            let ran = ran.clone();
            assert!(pool.spawn_turns(move || {
                ran.send(thread::current().id()).unwrap();
                assert!(!panics, "a job's");
                Turn::Done
            }));
            running.recv_timeout(std::time::Duration::from_secs(30)).expect("no thread runs it")
        };
        let first = run_on(true);
        assert_eq!(run_on(false), first);
    }

    /// Jobs waiting for one queued behind them hold no thread it needs, however many they are: as
    /// framers wait for their segments to be made durable, and for a disk that fails (board 19668).
    #[test]
    fn jobs_between_their_turns_hold_no_thread() {
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done, finished) = std::sync::mpsc::channel();
        let waiting = 2 * threads();
        for _ in 0..waiting {
            let (released, done) = (released.clone(), done.clone());
            assert!(spawn_turns(move || match released.load(Ordering::Acquire) {
                true => {
                    done.send(()).unwrap();
                    Turn::Done
                }
                false => Turn::Again,
            }));
        }
        assert!(spawn_turns(move || {
            released.store(true, Ordering::Release);
            Turn::Done
        }));
        for _ in 0..waiting {
            finished
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("jobs wait for one behind them, which has no thread");
        }
    }
}
