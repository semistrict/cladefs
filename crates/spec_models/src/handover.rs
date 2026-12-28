// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stateright model for the hand-over of one cell between hosts: one conditional write moves it.
//!
//! The head names the one directory that is the cell: `(own, copy)`, the host's incarnation and the
//! random ID in the directory's name (`<cell>.<copy>`). Every write of the head bumps `swaps`. A plan
//! is bound to the `(own, copy, swaps)` it was minted from, so that whatever writes the head kills it.
//!
//! 1. The source closes the cell, writes a durable `offered` marker beside it, and answers its digest.
//! 2. The target pulls into a directory of a fresh ID, checks the digest, and syncs it with a `staged`
//!    marker in it.
//! 3. The target moves the cell: one write of the head, from the plan's `(own, copy, swaps)` to itself
//!    and its directory. One whose move failed, or whose daemon died before it, asked again, goes on
//!    with the directory it staged.
//! 4. A source that wants its cell back first bumps `swaps`, and takes its marker away only then.
//! 5. A sweep on each host removes directories that the head doesn't name.
//! 6. The directory's ID says which plan it was staged for, so that a target asked again tells the cell
//!    that the plan moved there from one that came there otherwise ([`State::answers_moved`]).
//!
//! One step is a read of the head with the conditional write that depends on it, taken where the write
//! lands. A write whose answer is lost (`MoveLate`) lands at any later time, or never.
//!
//! The cells of a VM have no state in common, so one cell stands for each; `vm_move` has what a manager
//! does with several.

use stateright::{Model, Property, Representative};

use crate::check::{check_intact_sym, check_mutation, check_reaches};
use crate::liveness::{Fairness, StateGraph};

pub const HOSTS: usize = 3;
pub const COPIES: usize = 6;
pub const PLANS: usize = 3;
const NONE: u8 = u8::MAX;

/// What the protocol relies on, each with a mutation that leaves it out.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Rules {
    /// An offered cell opens only once a write of the head has killed the plan.
    pub reopen_bumps: bool,
    /// The sweep never removes the directory that the head names.
    pub sweep_spares_named: bool,
    /// The marker is on disk before the source answers the digest.
    pub offer_synced: bool,
    /// The marker goes only after the write that kills the plan.
    pub offer_outlives_bump: bool,
    /// Each receive writes a directory of its own, not one named by the plan.
    pub fresh_copy: bool,
    /// A receive goes on with a directory that a call before it left, only if its marker says that
    /// it is whole, for the same offer and digest.
    pub resume_checks_marker: bool,
    /// The staged directory is on disk before the head names it.
    pub stage_synced: bool,
    /// Only the host the plan names receives.
    pub target_is_named: bool,
    /// A decommissioned host takes no cell.
    pub target_not_decommissioned: bool,
    /// The source keeps its copy while the winner is decommissioned.
    pub kept_for_dead_winner: bool,
    /// A staged directory stays while a move that names it may still land.
    pub sweep_waits_for_plan: bool,
    /// The sweep claims the directory, which a receive has claimed while it writes it.
    pub sweep_takes_lock: bool,
    /// The pulled directory has the digest that the source gave.
    pub digest_checked: bool,
    /// The move is conditional on `swaps`, not on the owner and copy alone.
    pub move_checks_swaps: bool,
    /// The source starts only a plan that the head still agrees with.
    pub start_checks_plan: bool,
    /// The source offers the cell to one host at a time: another only once the first plan is dead.
    pub one_offer: bool,
    /// An abort is refused while the disk with the cell, which has any offer of it, can't be read.
    pub abort_sees_disk: bool,
    /// A waiter reads the head again, rather than wait for its own host's receive.
    pub wait_rereads: bool,
    /// A target answers that a plan moved the cell only if the head names a directory of that plan's.
    pub answer_checks_copy: bool,
}

impl Rules {
    pub const ALL: Self = Self {
        reopen_bumps: true,
        sweep_spares_named: true,
        offer_synced: true,
        offer_outlives_bump: true,
        fresh_copy: true,
        resume_checks_marker: true,
        stage_synced: true,
        target_is_named: true,
        target_not_decommissioned: true,
        kept_for_dead_winner: true,
        sweep_waits_for_plan: true,
        sweep_takes_lock: true,
        digest_checked: true,
        move_checks_swaps: true,
        start_checks_plan: true,
        one_offer: true,
        abort_sees_disk: true,
        wait_rereads: true,
        answer_checks_copy: true,
    };
}

/// How often each fault and each request from outside may happen.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Budget {
    pub opens: u8,
    pub commits: u8,
    pub plans: u8,
    pub starts: u8,
    pub receives: u8,
    pub pre_copies: u8,
    pub aborts: u8,
    pub waits: u8,
    pub bumps: u8,
    pub takes: u8,
    pub deletes: u8,
    pub crashes: u8,
    pub powers: u8,
    pub lates: u8,
    pub errors: u8,
    pub offlines: u8,
    pub losses: u8,
    pub decommissions: u8,
    pub misroutes: u8,
}

/// A request that is never used up, and so not counted.
const ALWAYS: u8 = u8::MAX;

fn spend(left: &mut u8) {
    if *left != ALWAYS {
        *left -= 1;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HandoverModel {
    pub hosts: usize,
    pub disks: u8,
    /// Whether the cell may be a persistent one, not only an ephemeral one.
    pub persistent: bool,
    pub budget: Budget,
    pub rules: Rules,
}

const NO_BUDGET: Budget = Budget {
    opens: 0,
    commits: 0,
    plans: 0,
    starts: 0,
    receives: 0,
    pre_copies: 0,
    aborts: 0,
    waits: 0,
    bumps: 0,
    takes: 0,
    deletes: 0,
    crashes: 0,
    powers: 0,
    lates: 0,
    errors: 0,
    offlines: 0,
    losses: 0,
    decommissions: 0,
    misroutes: 0,
};

impl HandoverModel {
    /// One plan, retried and aborted, with a crash, a power loss and a move that lands late.
    pub const ONCE: Self = Self {
        hosts: 2,
        disks: 1,
        persistent: false,
        budget: Budget {
            opens: 2,
            commits: 2,
            plans: 1,
            starts: 2,
            receives: 2,
            pre_copies: 1,
            aborts: 1,
            crashes: 1,
            powers: 1,
            lates: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// The cell leaves and comes back, with what the first hand-over left still about.
    pub const RETURN: Self = Self {
        hosts: 2,
        disks: 1,
        persistent: false,
        budget: Budget {
            opens: 2,
            commits: 1,
            plans: 3,
            starts: 3,
            receives: 3,
            aborts: 1,
            powers: 1,
            lates: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// Two disks a host, one of which a boot doesn't find.
    pub const DISKS: Self = Self {
        hosts: 2,
        disks: 2,
        persistent: false,
        budget: Budget {
            opens: 2,
            commits: 1,
            plans: 2,
            starts: 2,
            receives: 3,
            aborts: 1,
            crashes: 2,
            offlines: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// Three hosts, and calls that reach the wrong one.
    pub const THIRD: Self = Self {
        hosts: 3,
        disks: 1,
        persistent: false,
        budget: Budget {
            opens: 1,
            commits: 1,
            plans: 2,
            starts: 2,
            receives: 3,
            aborts: 1,
            lates: 1,
            misroutes: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// Hosts lost, replaced and decommissioned, one with its move still on the way.
    pub const LOST: Self = Self {
        hosts: 2,
        disks: 1,
        persistent: false,
        budget: Budget {
            opens: 1,
            commits: 1,
            plans: 2,
            starts: 2,
            receives: 2,
            aborts: 1,
            crashes: 1,
            lates: 1,
            losses: 1,
            decommissions: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// Takings, key rotation and deletion beside a hand-over, of a persistent cell too.
    pub const LIFECYCLE: Self = Self {
        hosts: 2,
        disks: 1,
        persistent: true,
        budget: Budget {
            opens: 1,
            commits: 1,
            plans: 2,
            starts: 2,
            receives: 2,
            aborts: 1,
            lates: 1,
            bumps: 1,
            takes: 1,
            deletes: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// A client that asks again for as long as it takes, and one that waits.
    pub const RETRIED: Self = Self {
        hosts: 2,
        disks: 1,
        persistent: false,
        budget: Budget {
            opens: 1,
            commits: 1,
            plans: 1,
            starts: ALWAYS,
            receives: ALWAYS,
            aborts: 1,
            waits: 1,
            powers: 1,
            lates: 1,
            errors: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };
}

/// A host's incarnation: another machine at the same address is another.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Inc {
    pub host: u8,
    pub num: u8,
}

impl Inc {
    const NONE: Self = Self { host: NONE, num: 0 };

    fn remap(self, p: &[u8; HOSTS]) -> Self {
        if self.host == NONE { self } else { Self { host: p[self.host as usize], ..self } }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum Life {
    Ephemeral,
    /// Its commits are in the bucket: any host may take it, and only `FinishCellHandover`
    /// or `DropCell` removes old copies.
    Persistent,
    /// Deleted by its owner.
    Ended,
    /// Ended by the collector, as its owner was decommissioned.
    Abandoned,
}

impl Life {
    fn live(self) -> bool {
        matches!(self, Self::Ephemeral | Self::Persistent)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Head {
    pub life: Life,
    pub own: Inc,
    pub copy: u8,
    pub swaps: u8,
}

/// The source's marker: the plan's `swaps` (0: no marker) and its target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Offer {
    pub swaps: u8,
    pub target: Inc,
}

impl Offer {
    const NONE: Self = Self { swaps: 0, target: Inc::NONE };
}

/// The files with a cell's last data, which a commit doesn't sync, as the log has the data too.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum Raw {
    Kept,
    Loose,
    /// A power loss took some: another digest, until an opening writes them again from the log.
    Torn,
}

/// What a digest tells apart.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Digest {
    pub ver: u8,
    pub torn: bool,
}

/// A directory `<cell>.<copy>`; its index is its ID. An ID is used again only once nothing has it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Dir {
    pub host: u8,
    pub disk: u8,
    /// It holds commits `1..=ver`.
    pub ver: u8,
    pub raw: Raw,
    /// All its files are there: false while it is pulled, and once part of it was removed.
    pub complete: bool,
    /// Its name is there, for a running daemon.
    pub present: bool,
    /// Its name and files are there after a power loss.
    pub durable: bool,
    pub offer: Offer,
    pub offer_on_disk: Offer,
    /// The target's marker: the `swaps` of the plan whose move may name it (0: none was sent).
    pub staged: u8,
    /// The plan that brought it.
    pub by: u8,
}

impl Dir {
    const FREE: Self = Self {
        host: NONE,
        disk: 0,
        ver: 0,
        raw: Raw::Kept,
        complete: false,
        present: false,
        durable: false,
        offer: Offer::NONE,
        offer_on_disk: Offer::NONE,
        staged: 0,
        by: NONE,
    };

    fn digest(&self) -> Digest {
        Digest { ver: self.ver, torn: self.raw == Raw::Torn }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Plan {
    pub src: Inc,
    pub tgt: Inc,
    pub copy: u8,
    pub swaps: u8,
    /// What the source answered last.
    pub digest: Option<Digest>,
    /// An abort said that it is over and the cell stays.
    pub aborted: bool,
    pub used: bool,
}

impl Plan {
    const FREE: Self = Self {
        src: Inc::NONE,
        tgt: Inc::NONE,
        copy: 0,
        swaps: 0,
        digest: None,
        aborted: false,
        used: false,
    };

    fn minted(&self) -> bool {
        self.swaps != 0
    }

    /// Whether `head` is still the one that the plan was minted from.
    fn agrees(&self, head: &Head) -> bool {
        head.life.live()
            && head.own == self.src
            && head.copy == self.copy
            && head.swaps == self.swaps
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum Phase {
    Up,
    Down,
    Lost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum Receive {
    Idle,
    /// The directory is made, and not all in it.
    Pulling {
        plan: u8,
        copy: u8,
    },
    /// What was pulled has the source's digest.
    Pulled {
        plan: u8,
        copy: u8,
    },
    /// It is synced: the move is next.
    Staged {
        plan: u8,
        copy: u8,
    },
}

impl Receive {
    /// Its plan, and the directory it writes.
    fn of(self) -> Option<(u8, u8)> {
        match self {
            Self::Idle => None,
            Self::Pulling { plan, copy }
            | Self::Pulled { plan, copy }
            | Self::Staged { plan, copy } => Some((plan, copy)),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Host {
    pub inc: u8,
    pub phase: Phase,
    pub offline: u8,
    /// Incarnations of this address with a tombstone, a bit each.
    pub tombstones: u8,
    /// The directory a VM has open.
    pub open: u8,
    pub receive: Receive,
    /// The directory a sweep found that the head doesn't name.
    pub sweep: u8,
    /// The plan a waiter waits for, and whether a receive here woke it.
    pub wait: u8,
    pub woken: bool,
}

/// A move sent whose answer was lost.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Late {
    pub plan: u8,
    pub copy: u8,
    pub own: Inc,
}

/// Steps that broke a property which no state shows.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Broken {
    pub abort_is_final: bool,
    pub plan_used_once: bool,
    pub moved_to_named: bool,
    pub moved_by_decommissioned: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct State {
    pub head: Head,
    pub dirs: [Dir; COPIES],
    pub plans: [Plan; PLANS],
    pub hosts: [Host; HOSTS],
    pub late: Option<Late>,
    /// Commits acknowledged.
    pub acked: u8,
    /// The host that the head names was lost, which loses an ephemeral cell.
    pub lost: bool,
    /// The copy that a move left behind, where the move landed after its target's tombstone.
    pub orphaned_by_late: u8,
    pub broken: Broken,
    /// How many moves have landed, for the witnesses.
    pub moves: u8,
    /// Whether a receive went on with a directory staged before it, for the witness.
    pub resumed: bool,
    pub left: Budget,
}

impl State {
    fn inc(&self, h: usize) -> Inc {
        Inc { host: h as u8, num: self.hosts[h].inc }
    }

    fn up(&self, h: usize) -> bool {
        self.hosts[h].phase == Phase::Up
    }

    fn decommissioned(&self, inc: Inc) -> bool {
        inc.host != NONE && self.hosts[inc.host as usize].tombstones & (1 << inc.num) != 0
    }

    fn online(&self, h: usize, disk: u8) -> bool {
        self.hosts[h].offline & (1 << disk) == 0
    }

    /// Host `h`'s running daemon finds directory `k`.
    fn finds(&self, h: usize, k: usize) -> bool {
        let d = &self.dirs[k];
        self.up(h) && d.host as usize == h && d.present && self.online(h, d.disk)
    }

    fn owns(&self, h: usize) -> bool {
        self.head.life.live() && self.head.own == self.inc(h)
    }

    /// Nobody on host `h` has directory `k` claimed. Claims are of directories, not of the cell: a VM
    /// that has the cell open for good doesn't keep its other directories from being swept.
    fn claimable(&self, h: usize, k: usize) -> bool {
        let host = &self.hosts[h];
        host.open as usize != k
            && host.sweep as usize != k
            && host.receive.of().is_none_or(|(_, copy)| copy as usize != k)
    }

    fn named(&self, k: usize) -> bool {
        self.head.life.live()
            && self.head.copy as usize == k
            && self.dirs[k].host == self.head.own.host
    }

    /// An ID that nothing has.
    fn fresh(&self) -> Option<usize> {
        (0..COPIES).find(|&k| {
            self.dirs[k] == Dir::FREE
                && self.head.copy as usize != k
                && !self.plans.iter().any(|p| p.minted() && p.copy as usize == k)
                && self.late.is_none_or(|l| l.copy as usize != k)
        })
    }

    /// Whether host `h`'s sweep may remove its directory `k`, by the head as it is now.
    fn sweepable(&self, k: usize, rules: &Rules) -> bool {
        let d = &self.dirs[k];
        if self.named(k) {
            return !rules.sweep_spares_named;
        }
        // A move that names it may still be on its way for as long as its plan agrees with the head.
        if rules.sweep_waits_for_plan
            && d.staged != 0
            && self.head.life.live()
            && self.head.swaps <= d.staged
        {
            return false;
        }
        // A persistent cell's old copies are for `DropCell`, but for those that never were the cell.
        if self.head.life == Life::Persistent && (d.staged == 0 || d.offer != Offer::NONE) {
            return false;
        }
        if rules.kept_for_dead_winner && d.offer != Offer::NONE {
            let winner = if self.head.life.live() { self.head.own } else { d.offer.target };
            if self.decommissioned(winner) {
                return false;
            }
        }
        true
    }

    /// The move of `plan` to directory `copy` of `own` lands.
    fn land(&mut self, plan: u8, copy: u8, own: Inc, late: bool, rules: &Rules) -> bool {
        let p = self.plans[plan as usize];
        let agrees = if rules.move_checks_swaps {
            p.agrees(&self.head)
        } else {
            self.head.life.live() && self.head.own == p.src && self.head.copy == p.copy
        };
        if !agrees {
            return false;
        }
        self.broken.abort_is_final |= p.aborted;
        self.broken.plan_used_once |= p.used;
        self.broken.moved_to_named |= own != p.tgt;
        self.broken.moved_by_decommissioned |= !late && self.decommissioned(own);
        // A target decommissioned by mistake may still hand the cell on, which ends this.
        let orphans = self.decommissioned(own) && self.head.life == Life::Ephemeral && !self.lost;
        self.orphaned_by_late = if orphans { self.head.copy } else { NONE };
        // The bucket can't tell a move that lands after its host was lost from a host lost after its
        // move: both lose the cell. Only a tombstone does, and `kept_for_dead_winner` holds there.
        self.lost = self.hosts[own.host as usize].phase == Phase::Lost
            || self.inc(own.host as usize) != own;
        self.plans[plan as usize].used = true;
        self.head = Head { own, copy, swaps: self.head.swaps + 1, ..self.head };
        self.moves += 1;
        true
    }

    /// Whether host `h`, asked to receive the cell by plan `g`, answers that it did.
    pub fn answers_moved(&self, h: usize, g: usize, rules: &Rules) -> bool {
        let (p, k) = (&self.plans[g], self.head.copy as usize);
        p.minted()
            && p.tgt == self.inc(h)
            && self.owns(h)
            && self.finds(h, k)
            && (!rules.answer_checks_copy || self.dirs[k].by as usize == g)
    }

    /// No target answers that a plan moved the cell which didn't.
    pub fn answers_own_move_alone(&self, rules: &Rules) -> bool {
        (0..HOSTS)
            .all(|h| (0..PLANS).all(|g| self.plans[g].used || !self.answers_moved(h, g, rules)))
    }

    fn stop(&mut self, h: usize, phase: Phase) {
        let host = &mut self.hosts[h];
        host.phase = phase;
        host.offline = 0;
        host.open = NONE;
        host.receive = Receive::Idle;
        host.sweep = NONE;
        host.wait = NONE;
        host.woken = false;
    }

    fn receiving_ends(&mut self, h: usize) {
        self.hosts[h].receive = Receive::Idle;
        self.hosts[h].woken = self.hosts[h].wait != NONE;
    }

    pub fn one_writer(&self) -> bool {
        self.hosts.iter().filter(|h| h.open != NONE).count() <= 1
    }

    /// A VM only ever has every commit before it.
    pub fn no_stale_copy_served(&self) -> bool {
        self.hosts.iter().all(|h| h.open == NONE || self.dirs[h.open as usize].ver == self.acked)
    }

    /// The directory that the head names is on its owner's disk, whole, with every commit.
    pub fn owner_holds_every_commit(&self) -> bool {
        let d = &self.dirs[self.head.copy as usize];
        !self.head.life.live()
            || self.lost
            || (self.named(self.head.copy as usize)
                && d.present
                && d.durable
                && d.complete
                && d.ver == self.acked)
    }

    /// A move that lands after its target was decommissioned doesn't cost the source's copy.
    pub fn kept_for_dead_winner(&self) -> bool {
        self.orphaned_by_late == NONE || {
            let d = &self.dirs[self.orphaned_by_late as usize];
            d.present && d.durable && d.complete && d.ver == self.acked
        }
    }

    fn permute(&self, p: &[u8; HOSTS]) -> Self {
        let mut out = *self;
        out.head.own = self.head.own.remap(p);
        for d in &mut out.dirs {
            if d.host != NONE {
                d.host = p[d.host as usize];
            }
            d.offer.target = d.offer.target.remap(p);
            d.offer_on_disk.target = d.offer_on_disk.target.remap(p);
        }
        for plan in &mut out.plans {
            plan.src = plan.src.remap(p);
            plan.tgt = plan.tgt.remap(p);
        }
        for (h, &to) in p.iter().enumerate() {
            out.hosts[to as usize] = self.hosts[h];
        }
        if let Some(late) = &mut out.late {
            late.own = late.own.remap(p);
        }
        out
    }
}

impl Representative for State {
    fn representative(&self) -> Self {
        const PERMS: [[u8; HOSTS]; 6] =
            [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
        PERMS.iter().map(|p| self.permute(p)).min().expect("there are permutations")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    Open(u8),
    Commit(u8),
    Close(u8),
    /// A plan to move the cell to a host, from the head as it is.
    Mint(u8),
    /// The source closes the cell, marks it offered, and answers its digest.
    Start(u8),
    /// The source kills the plan of its marker, to have the cell back.
    Reopen(u8),
    /// The source takes a dead plan's marker away.
    ClearOffer(u8),
    Abort(u8),
    Receive(u8, u8, u8),
    /// A receive on a host finds the directory that one before it staged, and moves with that.
    Resume(u8, u8),
    /// A copy round while the cell may be open: nothing checks what it brings.
    PreCopy(u8),
    Pull(u8),
    Sync(u8),
    Move(u8),
    MoveLate(u8),
    ReceiveFails(u8),
    /// A receive whose plan is dead ends.
    ReceiveGivesUp(u8),
    LateLands,
    SweepFinds(u8, u8),
    SweepRemoves(u8),
    SweepSyncs(u8),
    Wait(u8, u8),
    WaitReturns(u8),
    /// Any other write of the head, such as a key rotation's.
    Bump,
    Take(u8),
    Delete(u8),
    Abandon,
    Crash(u8),
    /// The outcome of each directory, two bits each, by its index.
    PowerLoss(u8, u16),
    Restart(u8, u8),
    Lose(u8),
    Replace(u8),
    Decommission(u8, u8),
}

/// How many ways a power loss may leave `d`: the ways are `after_power`'s.
fn power_outcomes(d: &Dir, h: usize) -> u16 {
    if d.host as usize != h {
        1
    } else if !d.durable || d.raw == Raw::Loose && d.present {
        2
    } else if !d.present {
        3
    } else {
        1
    }
}

fn after_power(d: &Dir, outcome: u16) -> Dir {
    let mut d = *d;
    d.offer = d.offer_on_disk;
    if !d.durable {
        // What was not synced is gone, or some of it is there.
        return if outcome == 0 {
            Dir::FREE
        } else {
            Dir { complete: false, durable: true, staged: 0, ..d }
        };
    }
    if !d.present {
        // Its removal was not synced: it is gone, or back in part, or back whole.
        return match outcome {
            0 => Dir::FREE,
            1 => Dir { present: true, complete: false, ..d },
            _ => Dir { present: true, ..d },
        };
    }
    if d.raw == Raw::Loose && outcome == 1 {
        d.raw = Raw::Torn;
    }
    d
}

impl Model for HandoverModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        let host = Host {
            inc: 0,
            phase: Phase::Up,
            offline: 0,
            tombstones: 0,
            open: NONE,
            receive: Receive::Idle,
            sweep: NONE,
            wait: NONE,
            woken: false,
        };
        let mut dirs = [Dir::FREE; COPIES];
        dirs[0] = Dir { host: 0, complete: true, present: true, durable: true, ..Dir::FREE };
        let state = |life| State {
            head: Head { life, own: Inc { host: 0, num: 0 }, copy: 0, swaps: 1 },
            dirs,
            plans: [Plan::FREE; PLANS],
            hosts: [host; HOSTS],
            late: None,
            acked: 0,
            lost: false,
            orphaned_by_late: NONE,
            broken: Broken::default(),
            moves: 0,
            resumed: false,
            left: self.budget,
        };
        let mut states = vec![state(Life::Ephemeral)];
        if self.persistent {
            states.push(state(Life::Persistent));
        }
        states
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        let rules = &self.rules;
        let head = &s.head;
        for h in 0..self.hosts {
            let (n, host, me) = (h as u8, &s.hosts[h], s.inc(h));
            match host.phase {
                Phase::Down => {
                    // A decommissioned incarnation doesn't start again.
                    if !s.decommissioned(me) {
                        actions.push(Action::Restart(n, 0));
                        if s.left.offlines > 0 {
                            actions.extend((0..self.disks).map(|d| Action::Restart(n, 1 << d)));
                        }
                    }
                    if s.left.losses > 0 {
                        actions.push(Action::Lose(n));
                    }
                    if s.left.decommissions > 0 && !s.decommissioned(me) {
                        actions.push(Action::Decommission(n, me.num));
                    }
                    continue;
                }
                Phase::Lost => {
                    actions.push(Action::Replace(n));
                    if s.left.decommissions > 0 && !s.decommissioned(me) {
                        actions.push(Action::Decommission(n, me.num));
                    }
                    continue;
                }
                Phase::Up => {}
            }

            // The cell's own directory here, by the head.
            let mine = head.copy as usize;
            if s.owns(h) && s.finds(h, mine) {
                let offer = s.dirs[mine].offer;
                if s.claimable(h, mine) {
                    if (offer == Offer::NONE || !rules.reopen_bumps) && s.left.opens > 0 {
                        actions.push(Action::Open(n));
                    }
                    if offer.swaps == head.swaps {
                        actions.push(Action::Reopen(n));
                    }
                    if offer != Offer::NONE
                        && (offer.swaps < head.swaps || !rules.offer_outlives_bump)
                    {
                        actions.push(Action::ClearOffer(n));
                    }
                    if s.left.deletes > 0 {
                        actions.push(Action::Delete(n));
                    }
                }
                if host.open != NONE {
                    actions.push(Action::Close(n));
                    if s.left.commits > 0 {
                        actions.push(Action::Commit(n));
                    }
                }
            }
            for (g, p) in s.plans.iter().enumerate() {
                let g8 = g as u8;
                if !p.minted() {
                    continue;
                }
                if s.left.starts > 0
                    && p.src == me
                    && host.sweep as usize != mine
                    && s.owns(h)
                    && s.finds(h, mine)
                    && (p.agrees(head) || !rules.start_checks_plan)
                    && (!rules.one_offer
                        || s.dirs[mine].offer.swaps != head.swaps
                        || s.dirs[mine].offer.target == p.tgt)
                {
                    actions.push(Action::Start(g8));
                }
                // An abort where the cell is, by a copy that a move would have changed for good.
                if s.left.aborts > 0
                    && p.src == me
                    && s.owns(h)
                    && head.copy == p.copy
                    && (s.finds(h, mine) || !rules.abort_sees_disk)
                {
                    actions.push(Action::Abort(g8));
                }
                if s.left.receives > 0
                    && host.receive == Receive::Idle
                    && p.agrees(head)
                    && (p.tgt == me
                        || (!rules.target_is_named && p.src != me && s.left.misroutes > 0))
                    && s.fresh().is_some()
                {
                    actions.extend(
                        (0..self.disks)
                            .filter(|&d| s.online(h, d))
                            .map(|d| Action::Receive(n, g8, d)),
                    );
                    actions.extend((0..COPIES).filter_map(|k| {
                        let d = &s.dirs[k];
                        let whole = d.staged == p.swaps && Some(d.digest()) == p.digest;
                        let resumed = d.by == g8
                            && s.finds(h, k)
                            && s.claimable(h, k)
                            && (whole || !rules.resume_checks_marker);
                        resumed.then_some(Action::Resume(n, k as u8))
                    }));
                }
                if s.left.waits > 0 && host.wait == NONE && p.tgt == me && p.agrees(head) {
                    actions.push(Action::Wait(n, g8));
                }
            }
            match host.receive {
                Receive::Idle => {}
                Receive::Pulling { plan, .. } => {
                    let p = &s.plans[plan as usize];
                    if s.finds(p.src.host as usize, p.copy as usize) {
                        if p.digest.is_some() {
                            actions.push(Action::Pull(n));
                        } else if s.left.pre_copies > 0 {
                            actions.push(Action::PreCopy(n));
                        }
                    }
                }
                Receive::Pulled { .. } => actions.push(Action::Sync(n)),
                Receive::Staged { .. } => {
                    if !rules.target_not_decommissioned || !s.decommissioned(me) {
                        actions.push(Action::Move(n));
                        if s.left.lates > 0 && s.late.is_none() {
                            actions.push(Action::MoveLate(n));
                        }
                    }
                }
            }
            if host.receive != Receive::Idle && s.left.errors > 0 {
                actions.push(Action::ReceiveFails(n));
            }
            if let Some((plan, _)) = host.receive.of()
                && !s.plans[plan as usize].agrees(head)
            {
                actions.push(Action::ReceiveGivesUp(n));
            }
            if host.sweep == NONE {
                for k in 0..COPIES {
                    if s.finds(h, k)
                        && (s.claimable(h, k) || !rules.sweep_takes_lock)
                        && s.sweepable(k, rules)
                    {
                        actions.push(Action::SweepFinds(n, k as u8));
                    }
                }
            } else {
                actions.push(Action::SweepRemoves(n));
            }
            if s.dirs.iter().any(|d| d.host == n && !d.present && s.online(h, d.disk)) {
                actions.push(Action::SweepSyncs(n));
            }
            if host.wait != NONE
                && if rules.wait_rereads {
                    !s.plans[host.wait as usize].agrees(head)
                } else {
                    host.woken
                }
            {
                actions.push(Action::WaitReturns(n));
            }
            // A taking of a persistent cell, whose commits are in the bucket.
            if head.life == Life::Persistent
                && s.left.takes > 0
                && !s.owns(h)
                && host.receive == Receive::Idle
                && s.fresh().is_some()
            {
                actions.push(Action::Take(n));
            }
            if s.left.crashes > 0 {
                actions.push(Action::Crash(n));
            }
            if s.left.powers > 0 {
                let mut all = vec![0u16];
                for (k, d) in s.dirs.iter().enumerate() {
                    let ways = power_outcomes(d, h);
                    all = (0..ways)
                        .flat_map(|w| all.iter().map(move |bits| bits | w << (2 * k)))
                        .collect();
                }
                actions.extend(all.into_iter().map(|bits| Action::PowerLoss(n, bits)));
            }
            if s.left.losses > 0 {
                actions.push(Action::Lose(n));
            }
            // An operator takes a live host that owns nothing for a dead one.
            if s.left.decommissions > 0 && head.own != me && !s.decommissioned(me) {
                actions.push(Action::Decommission(n, me.num));
            }
        }
        if head.life.live()
            && s.left.plans > 0
            && s.plans.iter().any(|p| !p.minted())
            && s.up(head.own.host as usize)
            && s.owns(head.own.host as usize)
        {
            actions.extend(
                (0..self.hosts)
                    .filter(|&t| s.up(t) && t != head.own.host as usize)
                    .map(|t| Action::Mint(t as u8)),
            );
        }
        if head.life.live() && s.left.bumps > 0 {
            actions.push(Action::Bump);
        }
        if head.life == Life::Ephemeral && s.decommissioned(head.own) {
            actions.push(Action::Abandon);
        }
        if s.late.is_some() {
            actions.push(Action::LateLands);
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut s = *last;
        let rules = &self.rules;
        let mine = s.head.copy as usize;
        match action {
            Action::Open(h) => {
                spend(&mut s.left.opens);
                s.hosts[h as usize].open = s.head.copy;
                let d = &mut s.dirs[mine];
                d.offer = Offer::NONE;
                if d.raw == Raw::Torn {
                    d.raw = Raw::Loose;
                }
                // Decommissioned by mistake, its target serves after all: it is the only one to.
                s.orphaned_by_late = NONE;
            }
            Action::Commit(h) => {
                spend(&mut s.left.commits);
                let d = &mut s.dirs[s.hosts[h as usize].open as usize];
                // A directory that lacks a commit never comes to hold them all.
                if d.ver == s.acked {
                    d.ver += 1;
                }
                d.raw = Raw::Loose;
                s.acked += 1;
            }
            Action::Close(h) => s.hosts[h as usize].open = NONE,
            Action::Mint(t) => {
                spend(&mut s.left.plans);
                let g = s.plans.iter().position(|p| !p.minted())?;
                s.plans[g] = Plan {
                    src: s.head.own,
                    tgt: s.inc(t as usize),
                    copy: s.head.copy,
                    swaps: s.head.swaps,
                    ..Plan::FREE
                };
            }
            Action::Start(g) => {
                spend(&mut s.left.starts);
                let p = &mut s.plans[g as usize];
                let h = p.src.host as usize;
                s.hosts[h].open = NONE;
                let d = &mut s.dirs[mine];
                d.offer = Offer { swaps: p.swaps, target: p.tgt };
                if rules.offer_synced {
                    d.offer_on_disk = d.offer;
                }
                p.digest = Some(d.digest());
            }
            Action::Reopen(_) => s.head.swaps += 1,
            // Not synced: a marker that a power loss brings back is a dead plan's.
            Action::ClearOffer(_) => {
                s.dirs[mine].offer = Offer::NONE;
                if !rules.offer_outlives_bump {
                    s.dirs[mine].offer_on_disk = Offer::NONE;
                }
            }
            Action::Abort(g) => {
                spend(&mut s.left.aborts);
                let p = &mut s.plans[g as usize];
                if p.agrees(&s.head) && last.finds(p.src.host as usize, mine) {
                    s.head.swaps += 1;
                }
                p.aborted = true;
            }
            Action::Receive(t, g, disk) => {
                spend(&mut s.left.receives);
                if s.plans[g as usize].tgt != s.inc(t as usize) {
                    spend(&mut s.left.misroutes);
                }
                let k = s
                    .dirs
                    .iter()
                    .position(|d| !rules.fresh_copy && d.host == t && d.by == g && d.present)
                    .or_else(|| s.fresh())?;
                s.dirs[k] = Dir { host: t, disk, present: true, by: g, ..Dir::FREE };
                s.hosts[t as usize].receive = Receive::Pulling { plan: g, copy: k as u8 };
            }
            Action::Resume(t, k) => {
                spend(&mut s.left.receives);
                let plan = s.dirs[k as usize].by;
                s.hosts[t as usize].receive = Receive::Staged { plan, copy: k };
                s.resumed = true;
            }
            Action::PreCopy(t) => {
                spend(&mut s.left.pre_copies);
                let Receive::Pulling { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                let from = s.dirs[s.plans[plan as usize].copy as usize];
                let d = &mut s.dirs[copy as usize];
                (d.ver, d.complete) = (from.ver, from.complete);
            }
            Action::Pull(t) => {
                let Receive::Pulling { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                let p = s.plans[plan as usize];
                let from = s.dirs[p.copy as usize];
                // Nothing here relies on the source to refuse: it may have the cell open again.
                if !rules.digest_checked && s.dirs[copy as usize].complete {
                    // Taken for the whole copy, as the pre-copy left it.
                    s.hosts[t as usize].receive = Receive::Pulled { plan, copy };
                } else if Some(from.digest()) != p.digest {
                    s.receiving_ends(t as usize);
                } else {
                    let d = &mut s.dirs[copy as usize];
                    d.ver = from.ver;
                    d.raw = if from.raw == Raw::Torn { Raw::Torn } else { Raw::Kept };
                    d.complete = from.complete;
                    s.hosts[t as usize].receive = Receive::Pulled { plan, copy };
                }
            }
            Action::Sync(t) => {
                let Receive::Pulled { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                let d = &mut s.dirs[copy as usize];
                d.staged = s.plans[plan as usize].swaps;
                d.durable = rules.stage_synced;
                s.hosts[t as usize].receive = Receive::Staged { plan, copy };
            }
            Action::Move(t) => {
                let Receive::Staged { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                s.land(plan, copy, s.inc(t as usize), false, rules);
                s.receiving_ends(t as usize);
            }
            Action::MoveLate(t) => {
                let Receive::Staged { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                spend(&mut s.left.lates);
                s.late = Some(Late { plan, copy, own: s.inc(t as usize) });
                s.receiving_ends(t as usize);
            }
            Action::ReceiveFails(t) => {
                spend(&mut s.left.errors);
                s.receiving_ends(t as usize);
            }
            Action::ReceiveGivesUp(t) => s.receiving_ends(t as usize),
            Action::LateLands => {
                let Late { plan, copy, own } = s.late.take()?;
                s.land(plan, copy, own, true, rules);
            }
            Action::SweepFinds(h, k) => s.hosts[h as usize].sweep = k,
            Action::SweepRemoves(h) => {
                let k = s.hosts[h as usize].sweep as usize;
                s.hosts[h as usize].sweep = NONE;
                if s.dirs[k].durable {
                    s.dirs[k].present = false;
                } else {
                    s.dirs[k] = Dir::FREE;
                }
            }
            Action::SweepSyncs(h) => {
                for d in &mut s.dirs {
                    if d.host == h && !d.present && last.online(h as usize, d.disk) {
                        *d = Dir::FREE;
                    }
                }
            }
            Action::Wait(h, g) => {
                spend(&mut s.left.waits);
                s.hosts[h as usize].wait = g;
            }
            Action::WaitReturns(h) => {
                s.hosts[h as usize].wait = NONE;
                s.hosts[h as usize].woken = false;
            }
            Action::Bump => {
                spend(&mut s.left.bumps);
                s.head.swaps += 1;
            }
            Action::Take(h) => {
                spend(&mut s.left.takes);
                let k = s.fresh()?;
                s.dirs[k] = Dir {
                    host: h,
                    ver: s.acked,
                    complete: true,
                    present: true,
                    durable: true,
                    ..Dir::FREE
                };
                // The epoch fences the writer before it (`bucket`'s model).
                s.hosts[s.head.own.host as usize].open = NONE;
                s.lost = false;
                s.head = Head {
                    own: s.inc(h as usize),
                    copy: k as u8,
                    swaps: s.head.swaps + 1,
                    ..s.head
                };
            }
            Action::Delete(_) => {
                spend(&mut s.left.deletes);
                s.head.life = Life::Ended;
                s.head.swaps += 1;
            }
            Action::Abandon => {
                s.head.life = Life::Abandoned;
                s.head.swaps += 1;
            }
            Action::Crash(h) => {
                spend(&mut s.left.crashes);
                s.stop(h as usize, Phase::Down);
            }
            Action::PowerLoss(h, bits) => {
                spend(&mut s.left.powers);
                s.stop(h as usize, Phase::Down);
                for (k, d) in s.dirs.iter_mut().enumerate() {
                    if d.host == h {
                        *d = after_power(d, bits >> (2 * k) & 3);
                    }
                }
            }
            Action::Restart(h, offline) => {
                if offline != 0 {
                    spend(&mut s.left.offlines);
                }
                s.hosts[h as usize].phase = Phase::Up;
                s.hosts[h as usize].offline = offline;
            }
            Action::Lose(h) => {
                spend(&mut s.left.losses);
                s.stop(h as usize, Phase::Lost);
                s.lost |= s.head.life.live() && s.head.own == last.inc(h as usize);
                if s.orphaned_by_late != NONE && s.dirs[s.orphaned_by_late as usize].host == h {
                    s.orphaned_by_late = NONE;
                }
                for d in &mut s.dirs {
                    if d.host == h {
                        *d = Dir::FREE;
                    }
                }
            }
            Action::Replace(h) => {
                s.hosts[h as usize].phase = Phase::Up;
                s.hosts[h as usize].inc += 1;
            }
            Action::Decommission(h, num) => {
                spend(&mut s.left.decommissions);
                s.hosts[h as usize].tombstones |= 1 << num;
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("OneWriter", |_, s: &State| s.one_writer()),
            Property::always("NoStaleCopyServed", |_, s: &State| s.no_stale_copy_served()),
            Property::always("OwnerHoldsEveryCommit", |_, s: &State| s.owner_holds_every_commit()),
            Property::always("KeptForDeadWinner", |_, s: &State| s.kept_for_dead_winner()),
            Property::always("AbortIsFinal", |_, s: &State| !s.broken.abort_is_final),
            Property::always("PlanUsedOnce", |_, s: &State| !s.broken.plan_used_once),
            Property::always("MovedToNamedHost", |_, s: &State| !s.broken.moved_to_named),
            Property::always("NoMoveByDecommissioned", |_, s: &State| {
                !s.broken.moved_by_decommissioned
            }),
            Property::always("AnswersOwnMoveAlone", |m: &Self, s: &State| {
                s.answers_own_move_alone(&m.rules)
            }),
        ]
    }
}

type Holds = fn(&HandoverModel, &State) -> bool;

fn mutations(threads: usize) {
    const ONCE: HandoverModel = HandoverModel::ONCE;
    const LOST: HandoverModel = HandoverModel::LOST;
    const ALL: Rules = Rules::ALL;
    let owner: (&str, Holds) = ("OwnerHoldsEveryCommit", |_, s| s.owner_holds_every_commit());
    let kept: (&str, Holds) = ("KeptForDeadWinner", |_, s| s.kept_for_dead_winner());
    let abort: (&str, Holds) = ("AbortIsFinal", |_, s| !s.broken.abort_is_final);
    let named: (&str, Holds) = ("MovedToNamedHost", |_, s| !s.broken.moved_to_named);
    let dead: (&str, Holds) = ("NoMoveByDecommissioned", |_, s| !s.broken.moved_by_decommissioned);
    let answers: (&str, Holds) = ("AnswersOwnMoveAlone", |m, s| s.answers_own_move_alone(&m.rules));
    let all: [(&str, HandoverModel, Rules, (&'static str, Holds)); 18] = [
        ("NoReopenBump", ONCE, Rules { reopen_bumps: false, ..ALL }, owner),
        ("SweepsNamedCopy", ONCE, Rules { sweep_spares_named: false, ..ALL }, owner),
        ("NoOfferSync", ONCE, Rules { offer_synced: false, ..ALL }, owner),
        ("ClearsOfferFirst", ONCE, Rules { offer_outlives_bump: false, ..ALL }, owner),
        ("CopyNamedByPlan", ONCE, Rules { fresh_copy: false, ..ALL }, owner),
        ("ResumesPartial", ONCE, Rules { resume_checks_marker: false, ..ALL }, owner),
        ("NoStageSync", ONCE, Rules { stage_synced: false, ..ALL }, owner),
        ("NoTargetCheck", HandoverModel::THIRD, Rules { target_is_named: false, ..ALL }, named),
        ("NoTombstoneCheck", LOST, Rules { target_not_decommissioned: false, ..ALL }, dead),
        ("DropsToDeadWinner", LOST, Rules { kept_for_dead_winner: false, ..ALL }, kept),
        ("SweepsBeforeLateMove", ONCE, Rules { sweep_waits_for_plan: false, ..ALL }, owner),
        ("SweepsBesideReceive", ONCE, Rules { sweep_takes_lock: false, ..ALL }, owner),
        ("NoDigestCheck", ONCE, Rules { digest_checked: false, ..ALL }, owner),
        ("MoveIgnoresSwaps", ONCE, Rules { move_checks_swaps: false, ..ALL }, owner),
        ("AbortsUnseenOffer", HandoverModel::DISKS, Rules { abort_sees_disk: false, ..ALL }, abort),
        ("OffersToTwo", LOST, Rules { one_offer: false, ..ALL }, kept),
        (
            "StartsDeadPlan",
            HandoverModel::RETURN,
            Rules { start_checks_plan: false, move_checks_swaps: false, ..ALL },
            abort,
        ),
        (
            "AnswersForATake",
            HandoverModel::LIFECYCLE,
            Rules { answer_checks_copy: false, ..ALL },
            answers,
        ),
    ];
    for (label, model, rules, (name, holds)) in all {
        check_mutation(
            &format!("handover/{label}"),
            HandoverModel { rules, ..model },
            name,
            holds,
            threads,
        );
    }
}

fn witnesses(threads: usize) {
    let reaches = |label: &str, model, name, witness: Holds| {
        check_reaches(&format!("handover/Reaches{label}"), model, name, witness, threads);
    };
    reaches("Return", HandoverModel::RETURN, "Return", |_, s| {
        s.moves >= 2 && s.head.own.host == 0 && s.hosts[0].open != NONE && s.acked > 0
    });
    reaches("AbortedThenMoved", HandoverModel::RETURN, "AbortedThenMoved", |_, s| {
        s.moves > 0 && s.plans[0].aborted && s.plans[1].used
    });
    reaches("LateMoveLands", HandoverModel::ONCE, "LateMoveLands", |_, s| {
        s.moves > 0 && s.left.lates == 0 && s.late.is_none() && s.hosts[1].open != NONE
    });
    reaches("StagedThenResumed", HandoverModel::ONCE, "StagedThenResumed", |_, s| {
        s.moves > 0 && s.resumed && s.left.crashes == 0 && s.hosts[1].open != NONE
    });
    reaches("LateMoveToDead", HandoverModel::LOST, "LateMoveToDead", |_, s| {
        s.orphaned_by_late != NONE && s.head.life == Life::Abandoned
    });
    reaches("OldCopyBackOnline", HandoverModel::DISKS, "OldCopyBackOnline", |_, s| {
        // A disk that was away brings a source's old copy back beside the one that is the cell.
        s.moves >= 2
            && s.left.offlines == 0
            && s.hosts.iter().all(|h| h.offline == 0)
            && s.dirs.iter().filter(|d| d.host == s.head.own.host && d.present).count() >= 2
    });
    reaches("RemovedCopyBack", HandoverModel::RETURN, "RemovedCopyBack", |_, s| {
        s.left.powers == 0
            && s.moves > 0
            && s.dirs.iter().any(|d| d.present && !d.complete && d.offer != Offer::NONE)
    });
    reaches("TakenFromOffer", HandoverModel::LIFECYCLE, "TakenFromOffer", |_, s| {
        s.left.takes == 0 && s.dirs.iter().any(|d| d.offer != Offer::NONE)
    });
    reaches("AnsweredOnceOpen", HandoverModel::ONCE, "AnsweredOnceOpen", |m, s| {
        s.answers_moved(1, 0, &m.rules) && s.hosts[1].open != NONE && s.acked > 1
    });
}

/// What each daemon does of its own, and the collector: none of it waits for ever.
fn daemons() -> Fairness<State, Action> {
    let mut fair = Fairness::new()
        .wf(|_, a| matches!(a, Action::Abandon))
        .wf(|_, a| matches!(a, Action::LateLands));
    for h in 0..2u8 {
        fair = fair
            .wf(move |_, a| *a == Action::Restart(h, 0))
            .wf(move |_, a| {
                matches!(a, Action::Pull(t) | Action::Sync(t) | Action::Move(t) if *t == h)
            })
            .wf(move |_, a| *a == Action::ReceiveGivesUp(h))
            .wf(move |_, a| *a == Action::SweepRemoves(h))
            .wf(move |_, a| *a == Action::SweepSyncs(h))
            .wf(move |_, a| *a == Action::WaitReturns(h));
        for k in 0..COPIES as u8 {
            fair = fair.sf(move |_, a| *a == Action::SweepFinds(h, k));
        }
    }
    fair
}

/// A client asks again and again: for the digest, and for the receive.
fn persistent_client() -> Fairness<State, Action> {
    daemons().sf(|_, a| matches!(a, Action::Start(_))).sf(|_, a| matches!(a, Action::Receive(..)))
}

fn liveness() {
    const RETRIED: HandoverModel = HandoverModel::RETRIED;
    let waits = |s: &State| s.hosts.iter().any(|h| h.wait != NONE);
    let over = move |s: &State| {
        s.hosts.iter().any(|h| h.wait != NONE && !s.plans[h.wait as usize].agrees(&s.head))
    };
    let leftover = |s: &State, k: usize| {
        let d = &s.dirs[k];
        let writing =
            |(plan, copy): (u8, u8)| copy as usize == k && s.plans[plan as usize].agrees(&s.head);
        d.present
            && s.sweepable(k, &Rules::ALL)
            && !s.hosts[d.host as usize].receive.of().is_some_and(writing)
    };

    let graph = StateGraph::build(&RETRIED, &persistent_client());
    // A plan that nobody aborts moves the cell, whatever crash or lost answer came between.
    let started = |s: &State| s.plans[0].digest.is_some() && s.plans[0].agrees(&s.head);
    let result = graph.check_leads_to(started, move |s| !started(s));
    assert!(!result.violated, "handover: a retried plan must be decided");
    // Each copy that is not the cell goes, though the client may make another meanwhile.
    for k in 0..COPIES {
        let result = graph.check_leads_to(move |s| leftover(s, k), move |s| !leftover(s, k));
        assert!(!result.violated, "handover: leftovers must be swept");
    }
    let result = graph.check_leads_to(over, move |s| !waits(s));
    assert!(!result.violated, "handover: a wait must return once its plan is over");

    // Without retries nothing brings a plan to its end: the property isn't true of nothing.
    let small = HandoverModel {
        budget: Budget { powers: 0, lates: 0, errors: 0, ..RETRIED.budget },
        ..RETRIED
    };
    let once = StateGraph::build(&small, &daemons());
    assert!(once.check_leads_to(started, move |s| !started(s)).violated);
    let deaf = HandoverModel { rules: Rules { wait_rereads: false, ..Rules::ALL }, ..small };
    let deaf = StateGraph::build(&deaf, &persistent_client());
    assert!(
        deaf.check_leads_to(over, move |s| !waits(s)).violated,
        "mutation handover/WaitsForReceive must violate WaitReturns"
    );
}

pub fn run_all(threads: usize) {
    for model in [
        HandoverModel::ONCE,
        HandoverModel::THIRD,
        HandoverModel::LOST,
        HandoverModel::LIFECYCLE,
        HandoverModel::DISKS,
        HandoverModel::RETURN,
    ] {
        check_intact_sym(model, threads);
    }
    mutations(threads);
    witnesses(threads);
    liveness();
}
