// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stateright model for the hand-over of one cell between hosts: one conditional write moves it.
//!
//! A cell is in the memory of one daemon, which its files are of no use without: both go as the daemon
//! ends, and the next daemon on that host has another boot ID and no cells. The head names the one
//! copy that is the cell: `(own, copy)`, the daemon and the random ID the copy was drawn. Every write
//! of the head bumps `swaps`. A plan is bound to the `(own, copy, swaps)` it was minted from, so that
//! whatever writes the head kills it.
//!
//! 1. The source seals the cell, in memory still, and offers it: its index, and the digest of that and
//!    of its files. While the offer stands nobody commits, and the source neither writes the head, nor
//!    a state, nor records an acknowledgement.
//! 2. The target pulls into a copy of a fresh ID, checks the digest, and remembers it as staged.
//! 3. The target moves the cell: one write of the head, from the offer's `(own, copy, swaps)` to itself
//!    and its copy. Asked again, its move failed or unanswered, it goes on with the copy it staged.
//! 4. A source that wants its cell back (the VM came back, an abort, a drain) first writes the head as
//!    it is, which bumps `swaps`. Refused, it reads the head: the cell left only if that says so.
//! 5. A sweep on each host drops the copies that the head doesn't name and no move may come to name.
//!    A drain's last pass doesn't wait for that: it writes the head first, which kills the plan.
//! 6. The copy's ID says which plan it was staged for, so that a target asked again tells the cell
//!    that the plan moved there from one that came there otherwise ([`State::answers_moved`]).
//!
//! What a daemon's end loses is accepted: an ephemeral cell, and a persistent one's commits that the
//! bucket lacks (`peer_wal` has those that a backup holds). Nothing else may lose any, a drain's clean
//! exit among it. A daemon that never comes back is one where nothing more happens.
//!
//! One step is a read of the head with the conditional write that depends on it, taken where the write
//! lands. A write whose answer is lost ([`Action::MoveLost`], [`Action::WriteLost`]) lands at any later
//! time, or never. The offer, its seal and its index are one step too: what another host does between
//! them it may as well do just after, and what this one does is the lock's to keep out.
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
    /// Nobody commits while the offer stands.
    pub offer_seals: bool,
    /// The lock of the head is the offer's from its read of the head to its end: this daemon writes
    /// neither the head nor a state of the cell.
    pub offer_holds_lock: bool,
    /// Acknowledgements under way finish before the offer, and none start while it stands: one would
    /// let go of files that the offer's index names. They take no lock of the head's.
    pub offer_stops_acks: bool,
    /// The source starts only a plan that the head still agrees with.
    pub start_checks_plan: bool,
    /// An offered cell serves again only once a write of the head has killed the plan.
    pub reopen_bumps: bool,
    /// A withdrawal that was refused reads the head, which others write too: the cell left only if
    /// the head names another copy.
    pub refused_rereads: bool,
    /// A withdrawal whose answer was lost is not taken for done.
    pub lost_withdrawal_rereads: bool,
    /// A source that finds the cell gone drops it: it never serves it again.
    pub left_is_dropped: bool,
    /// An abort writes the head if its plan may move the cell still, whether or not the daemon asked
    /// has an offer of it.
    pub abort_writes_head: bool,
    /// Each receive brings a copy of its own, not one named by the plan.
    pub fresh_copy: bool,
    /// What is pulled has the digest that the source gave.
    pub digest_checked: bool,
    /// A receive goes on with a copy that a call before it left only if it was staged, whole, for the
    /// same offer and digest.
    pub resume_checks_staged: bool,
    /// A staged copy is for the daemon that received it alone.
    pub staged_is_its_daemons: bool,
    /// Only the daemon that the plan names receives an ephemeral cell.
    pub target_is_named: bool,
    /// A decommissioned host takes no cell.
    pub target_not_decommissioned: bool,
    /// The move is conditional on `swaps`, not on the owner and copy alone.
    pub move_checks_swaps: bool,
    /// The sweep never drops the copy that the head names.
    pub sweep_spares_named: bool,
    /// A staged copy stays while a move that names it may still land.
    pub sweep_waits_for_plan: bool,
    /// The sweep leaves a copy alone that a receive is bringing.
    pub sweep_spares_coming: bool,
    /// A drain drops a staged copy only once it has killed the plan that may name it.
    pub drain_fences_staged: bool,
    /// A drain ends the offers of its cells.
    pub drain_withdraws: bool,
    /// A waiter reads the head again, rather than wait for its own host's receive.
    pub wait_rereads: bool,
    /// A target answers that a plan moved the cell only if the head names a copy of that plan's.
    pub answer_checks_copy: bool,
}

impl Rules {
    pub const ALL: Self = Self {
        offer_seals: true,
        offer_holds_lock: true,
        offer_stops_acks: true,
        start_checks_plan: true,
        reopen_bumps: true,
        refused_rereads: true,
        lost_withdrawal_rereads: true,
        left_is_dropped: true,
        abort_writes_head: true,
        fresh_copy: true,
        digest_checked: true,
        resume_checks_staged: true,
        staged_is_its_daemons: true,
        target_is_named: true,
        target_not_decommissioned: true,
        move_checks_swaps: true,
        sweep_spares_named: true,
        sweep_waits_for_plan: true,
        sweep_spares_coming: true,
        drain_fences_staged: true,
        drain_withdraws: true,
        wait_rereads: true,
        answer_checks_copy: true,
    };
}

/// How often each fault and each request from outside may happen.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Budget {
    pub opens: u8,
    pub commits: u8,
    /// States of the cell that its daemon writes.
    pub records: u8,
    /// Writes of the head by the cell's own daemon for reasons of its own, such as another backup peer.
    pub writes: u8,
    pub plans: u8,
    pub receives: u8,
    pub pre_copies: u8,
    pub aborts: u8,
    pub waits: u8,
    pub takes: u8,
    pub deletes: u8,
    /// Daemons that crash, each with another after it.
    pub ends: u8,
    pub drains: u8,
    /// Moves whose answer is lost.
    pub lost_moves: u8,
    /// Writes of the head as it is whose answer is lost.
    pub lost_writes: u8,
    pub errors: u8,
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

/// Which kinds of cell a model begins with.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Kinds {
    Ephemeral,
    Persistent,
    Both,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HandoverModel {
    pub hosts: usize,
    pub kinds: Kinds,
    /// Whether a sweep drops a copy some time after the head told it to, with nothing held meanwhile.
    pub slow_sweep: bool,
    pub budget: Budget,
    pub rules: Rules,
}

const NO_BUDGET: Budget = Budget {
    opens: 0,
    commits: 0,
    records: 0,
    writes: 0,
    plans: 0,
    receives: 0,
    pre_copies: 0,
    aborts: 0,
    waits: 0,
    takes: 0,
    deletes: 0,
    ends: 0,
    drains: 0,
    lost_moves: 0,
    lost_writes: 0,
    errors: 0,
    decommissions: 0,
    misroutes: 0,
};

/// What may happen in each configuration, each fault a budget of its own. Every one has one cell, two
/// hosts and all of the rules, which is enough for most of what can go wrong: a hand-over is between two
/// hosts that share nothing but the head, and a fault's effect there is a write of the head or the loss of
/// a daemon's copies, whichever host caused it. So they differ in what meets a hand-over, not in size:
/// - [`HandoverModel::ONCE`] and [`HandoverModel::UPLOADED`] have one plan, and every fault of it at once:
///   a crash of either daemon, a move and a write of the head that land late, an abort, a receive that
///   fails, and one more commit than the offer has. Two cells of different kinds differ in what a source
///   does beside the offer alone.
/// - [`HandoverModel::RETURN`] has as many plans as bring what the first one left to meet the third.
/// - [`HandoverModel::THIRD`] has a host more, for the calls that reach the wrong one, and the two plans
///   to different targets that it takes.
/// - [`HandoverModel::LOST`], [`HandoverModel::DRAINED`] and [`HandoverModel::LIFECYCLE`] have a daemon's
///   clean end, its decommissioning, takes and deletions beside all that.
/// - [`HandoverModel::RETRIED`] has receives without end, for what has to come to pass.
///
/// None has two crashes: the second daemon at an address differs from the first in its number alone, and
/// nothing of the first is left for a third to find.
impl HandoverModel {
    /// One plan of an ephemeral cell, retried and aborted, with a crash, and writes that land late.
    pub const ONCE: Self = Self {
        hosts: 2,
        kinds: Kinds::Ephemeral,
        slow_sweep: true,
        budget: Budget {
            opens: 2,
            commits: 2,
            plans: 1,
            receives: 2,
            pre_copies: 1,
            aborts: 1,
            ends: 1,
            lost_moves: 1,
            lost_writes: 1,
            errors: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// One plan of a persistent cell, which its daemon uploads, records and writes the head of.
    pub const UPLOADED: Self = Self {
        hosts: 2,
        kinds: Kinds::Persistent,
        slow_sweep: false,
        budget: Budget {
            opens: 2,
            commits: 2,
            records: 2,
            writes: 1,
            plans: 1,
            receives: 2,
            aborts: 1,
            ends: 1,
            lost_moves: 1,
            lost_writes: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// The cell leaves and comes back, with what the first hand-over left still about.
    pub const RETURN: Self = Self {
        hosts: 2,
        kinds: Kinds::Ephemeral,
        slow_sweep: false,
        budget: Budget {
            opens: 2,
            commits: 1,
            plans: 3,
            receives: 3,
            aborts: 1,
            lost_moves: 1,
            lost_writes: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// Three hosts, and calls that reach the wrong one.
    pub const THIRD: Self = Self {
        hosts: 3,
        kinds: Kinds::Ephemeral,
        slow_sweep: false,
        budget: Budget {
            opens: 2,
            commits: 2,
            plans: 2,
            receives: 3,
            aborts: 1,
            ends: 1,
            lost_moves: 1,
            lost_writes: 1,
            misroutes: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// Daemons that crash, are drained and decommissioned, one with its move still on the way.
    pub const LOST: Self = Self {
        hosts: 2,
        kinds: Kinds::Both,
        slow_sweep: false,
        budget: Budget {
            opens: 1,
            commits: 1,
            plans: 2,
            receives: 2,
            aborts: 1,
            ends: 1,
            drains: 1,
            lost_moves: 1,
            decommissions: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// Takings, writes of the daemon's own and deletion beside a hand-over.
    pub const LIFECYCLE: Self = Self {
        hosts: 2,
        kinds: Kinds::Both,
        slow_sweep: false,
        budget: Budget {
            opens: 1,
            commits: 1,
            records: 1,
            writes: 1,
            plans: 2,
            receives: 2,
            aborts: 1,
            takes: 1,
            deletes: 1,
            lost_moves: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// A daemon that drains beside another that crashes, or that has a move of its own on the way.
    pub const DRAINED: Self = Self {
        hosts: 2,
        kinds: Kinds::Both,
        slow_sweep: false,
        budget: Budget {
            opens: 1,
            commits: 1,
            plans: 1,
            receives: 2,
            ends: 1,
            drains: 1,
            lost_moves: 1,
            lost_writes: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };

    /// A client that asks again for as long as it takes, and one that waits.
    pub const RETRIED: Self = Self {
        hosts: 2,
        kinds: Kinds::Both,
        slow_sweep: false,
        budget: Budget {
            opens: 1,
            commits: 1,
            plans: 1,
            receives: ALWAYS,
            aborts: 1,
            waits: 1,
            ends: 1,
            lost_moves: 1,
            errors: 1,
            ..NO_BUDGET
        },
        rules: Rules::ALL,
    };
}

/// A daemon: the next one at the same address is another.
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
    /// Its commits go to the bucket, from which any host may take it.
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

/// What a take finds in the bucket of a persistent cell.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Uploaded {
    /// The last commit that landed, named by a state or not: a take counts what landed past it.
    pub through: u8,
    /// The states written: what one says besides, a version dropped or shared, the next goes on from.
    pub states: u8,
}

/// What a digest tells apart: a copy's commits, and what its index says of the bucket.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Index {
    /// The cell's commits `1..=ver`.
    pub ver: u8,
    /// Those the bucket is known to have, whose files the daemon let go of.
    pub acked: u8,
    /// The states written of the cell.
    pub states: u8,
}

/// What the source says of the cell it offers, good for one move: the writes of the head before it,
/// and the digest.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Offer {
    pub swaps: u8,
    pub digest: Index,
}

/// What its daemon takes a copy for.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum Role {
    /// A receive is bringing it.
    Coming,
    /// Whole, for the move of an offer of these `swaps`.
    Staged(u8),
    /// The cell: nobody asks the head again before serving it.
    Cell,
}

/// A copy of the cell in a daemon's memory and boot directory; its index is its ID. An ID is used
/// again only once nothing has it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Copy {
    pub host: u8,
    pub role: Role,
    pub index: Index,
    /// All its files are there.
    pub whole: bool,
    /// The offer of it that stands.
    pub offer: Option<Offer>,
    /// The plan that brought it.
    pub by: u8,
}

impl Copy {
    const FREE: Self = Self {
        host: NONE,
        role: Role::Coming,
        index: Index { ver: 0, acked: 0, states: 0 },
        whole: false,
        offer: None,
        by: NONE,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Plan {
    pub src: Inc,
    pub tgt: Inc,
    pub copy: u8,
    /// 0: not minted.
    pub swaps: u8,
    /// What the source answered last.
    pub offer: Option<Offer>,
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
        offer: None,
        aborted: false,
        used: false,
    };

    fn minted(&self) -> bool {
        self.swaps != 0
    }

    /// Whether `head` has the cell in the copy that the plan moves.
    fn at_source(&self, head: &Head) -> bool {
        head.life.live() && head.own == self.src && head.copy == self.copy
    }

    /// Whether `head` is still the one that the plan was minted from.
    fn agrees(&self, head: &Head) -> bool {
        self.at_source(head) && head.swaps == self.swaps
    }

    /// Whether a move of the plan may land on `head`: by the offer, once the source made one.
    fn may_move(&self, head: &Head) -> bool {
        self.at_source(head) && head.swaps == self.offer.map_or(self.swaps, |offer| offer.swaps)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum Receive {
    Idle,
    /// The copy is made, and not all in it.
    Pulling {
        plan: u8,
        copy: u8,
    },
    /// What was pulled has the source's digest: the move is next.
    Staged {
        plan: u8,
        copy: u8,
    },
}

impl Receive {
    /// Its plan, and the copy it brings.
    fn of(self) -> Option<(u8, u8)> {
        match self {
            Self::Idle => None,
            Self::Pulling { plan, copy } | Self::Staged { plan, copy } => Some((plan, copy)),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Host {
    /// The daemon that runs there.
    pub inc: u8,
    /// Daemons of this address with a tombstone, a bit each.
    pub tombstones: u8,
    /// Daemons that ended as a drain does, a bit each: nothing may be lost by that.
    pub drained: u8,
    pub draining: bool,
    /// The copy a VM has open.
    pub open: u8,
    pub receive: Receive,
    /// The copy a slow sweep is about to drop.
    pub sweep: u8,
    /// The plan a waiter waits for, and whether a receive here woke it.
    pub wait: u8,
    pub woken: bool,
}

impl Host {
    const NEW: Self = Self {
        inc: 0,
        tombstones: 0,
        drained: 0,
        draining: false,
        open: NONE,
        receive: Receive::Idle,
        sweep: NONE,
        wait: NONE,
        woken: false,
    };
}

/// A move as its target sends it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Sent {
    pub plan: u8,
    pub copy: u8,
    pub own: Inc,
    /// What it is conditional on: those of the offer that the copy was staged for.
    pub swaps: u8,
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
    pub bucket: Uploaded,
    pub copies: [Copy; COPIES],
    pub plans: [Plan; PLANS],
    pub hosts: [Host; HOSTS],
    /// A move whose answer was lost.
    pub late: Option<Sent>,
    /// The `swaps` that a write of the head as it is, its answer lost, was conditional on (0: none).
    pub late_write: u8,
    /// Commits answered for.
    pub answered: u8,
    /// The daemon that the head names crashed, which loses what it alone had.
    pub lost: bool,
    pub broken: Broken,
    /// How many moves have landed, for the witnesses.
    pub moves: u8,
    /// Whether a receive went on with a copy staged before it, for the witness.
    pub resumed: bool,
    /// Whether a refused withdrawal found the cell at its source still, for the witness.
    pub kept_after_refusal: bool,
    pub left: Budget,
}

impl State {
    fn inc(&self, h: usize) -> Inc {
        Inc { host: h as u8, num: self.hosts[h].inc }
    }

    fn runs(&self, inc: Inc) -> bool {
        self.inc(inc.host as usize) == inc
    }

    fn decommissioned(&self, inc: Inc) -> bool {
        self.hosts[inc.host as usize].tombstones & (1 << inc.num) != 0
    }

    /// Host `h`'s daemon is the one that the head names.
    fn owns(&self, h: usize) -> bool {
        self.head.life.live() && self.head.own == self.inc(h)
    }

    fn named(&self, k: usize) -> bool {
        let host = self.copies[k].host;
        self.head.copy as usize == k && host != NONE && self.owns(host as usize)
    }

    /// The copy that host `h`'s daemon takes for the cell.
    fn cell_of(&self, h: usize) -> Option<usize> {
        // A copy offered may be left beside the one that came since: the newest is the cell.
        let cells = |k: &usize| {
            let c = &self.copies[*k];
            c.host as usize == h && c.role == Role::Cell
        };
        (0..COPIES).filter(cells).max_by_key(|&k| (self.named(k), self.copies[k].offer.is_none()))
    }

    /// An ID that nothing has.
    fn fresh(&self) -> Option<usize> {
        (0..COPIES).find(|&k| {
            self.copies[k] == Copy::FREE
                && self.head.copy as usize != k
                && !self.plans.iter().any(|p| p.minted() && p.copy as usize == k)
                && !self.hosts.iter().any(|h| {
                    h.sweep as usize == k || h.receive.of().is_some_and(|(_, of)| of as usize == k)
                })
                && self.late.is_none_or(|l| l.copy as usize != k)
        })
    }

    /// Whether the sweep may drop copy `k`, by the head as it is now. What it may drop it may drop for
    /// good: `swaps` never goes back, and no copy's ID is drawn again.
    fn sweepable(&self, k: usize, rules: &Rules) -> bool {
        let c = &self.copies[k];
        match c.role {
            Role::Coming => !rules.sweep_spares_coming,
            _ if self.named(k) => {
                !rules.sweep_spares_named && (c.offer.is_some() || c.role != Role::Cell)
            }
            // A move that names it may still be on its way for as long as the head is the offer's.
            Role::Staged(swaps) => {
                !(rules.sweep_waits_for_plan && self.head.life.live() && self.head.swaps <= swaps)
            }
            Role::Cell => c.offer.is_some(),
        }
    }

    fn drop_copy(&mut self, k: usize) {
        let h = self.copies[k].host as usize;
        if self.hosts[h].open as usize == k {
            self.hosts[h].open = NONE;
        }
        self.copies[k] = Copy::FREE;
    }

    fn write_head(&mut self) {
        self.head.swaps += 1;
    }

    /// The source, at whose daemon copy `k` is offered, has the cell back, or finds that it left.
    fn withdraw(&mut self, k: usize, rules: &Rules) {
        let Some(offer) = self.copies[k].offer else { return };
        let named = self.named(k);
        if named && self.head.swaps == offer.swaps {
            self.write_head();
            self.copies[k].offer = None;
        } else if named && rules.refused_rereads {
            self.copies[k].offer = None;
            self.kept_after_refusal = true;
        } else if named || rules.left_is_dropped {
            self.drop_copy(k);
        } else {
            self.copies[k].offer = None;
        }
    }

    /// The move that host `h` sends of the copy it staged for `plan`.
    fn sent(&self, h: usize, plan: u8, copy: u8) -> Option<Sent> {
        let Role::Staged(swaps) = self.copies[copy as usize].role else { return None };
        Some(Sent { plan, copy, own: self.inc(h), swaps })
    }

    /// A move lands, if the head is as it expects.
    fn land(&mut self, sent: Sent, late: bool, rules: &Rules) -> bool {
        let Sent { plan, copy, own, swaps } = sent;
        let p = self.plans[plan as usize];
        if !p.at_source(&self.head) || rules.move_checks_swaps && self.head.swaps != swaps {
            return false;
        }
        self.broken.abort_is_final |= p.aborted;
        self.broken.plan_used_once |= p.used;
        self.broken.moved_to_named |= self.head.life == Life::Ephemeral && own != p.tgt;
        self.broken.moved_by_decommissioned |= !late && self.decommissioned(own);
        // The bucket can't tell a move that lands after its daemon crashed from a crash after the
        // move: both lose what the bucket lacks, though the source has it all. A drain is no crash.
        let drained = self.hosts[own.host as usize].drained & (1 << own.num) != 0;
        self.lost = !self.runs(own) && !drained;
        self.plans[plan as usize].used = true;
        self.head = Head { own, copy, swaps: self.head.swaps + 1, ..self.head };
        self.moves += 1;
        true
    }

    /// Whether host `h`, asked to receive the cell by plan `g`, answers that it did.
    pub fn answers_moved(&self, h: usize, g: usize, rules: &Rules) -> bool {
        let (p, k) = (&self.plans[g], self.head.copy as usize);
        p.minted()
            && self.may_receive(h, p)
            && self.copies[k].host as usize == h
            && self.named(k)
            && (!rules.answer_checks_copy || self.copies[k].by as usize == g)
    }

    /// Whether `p` is for host `h`'s daemon. A persistent cell's plan needn't name one: the next daemon
    /// at the address may receive the cell as well.
    fn may_receive(&self, h: usize, p: &Plan) -> bool {
        match self.head.life {
            Life::Persistent => p.tgt.host as usize == h,
            _ => p.tgt == self.inc(h),
        }
    }

    /// No target answers that a plan moved the cell which didn't.
    pub fn answers_own_move_alone(&self, rules: &Rules) -> bool {
        (0..HOSTS)
            .all(|h| (0..PLANS).all(|g| self.plans[g].used || !self.answers_moved(h, g, rules)))
    }

    /// Host `h`'s daemon ends, and the next one starts there.
    fn end(&mut self, h: usize, rules: &Rules) {
        for k in 0..COPIES {
            if self.copies[k].host as usize != h {
                continue;
            }
            match self.copies[k].role {
                Role::Staged(_) if !rules.staged_is_its_daemons => self.copies[k].whole = false,
                _ => self.copies[k] = Copy::FREE,
            }
        }
        let Host { inc, tombstones, drained, .. } = self.hosts[h];
        self.hosts[h] = Host { inc: inc + 1, tombstones, drained, ..Host::NEW };
    }

    /// A receive on host `h` ends. What it brought of a copy that wasn't staged goes with it.
    fn receiving_ends(&mut self, h: usize, rules: &Rules) {
        if let Receive::Pulling { copy, .. } = self.hosts[h].receive
            && rules.resume_checks_staged
        {
            self.copies[copy as usize] = Copy::FREE;
        }
        self.hosts[h].receive = Receive::Idle;
        self.hosts[h].woken = self.hosts[h].wait != NONE;
    }

    pub fn one_writer(&self) -> bool {
        self.hosts.iter().filter(|h| h.open != NONE).count() <= 1
    }

    /// Whether the index of copy `k` says all that was answered for, and all that the bucket's states do.
    fn current(&self, k: usize) -> bool {
        let Index { ver, states, .. } = self.copies[k].index;
        ver == self.answered && states == self.bucket.states
    }

    /// A VM only ever has every commit before it, in a cell that goes on from the bucket's newest state.
    pub fn no_stale_copy_served(&self) -> bool {
        self.hosts.iter().all(|h| h.open == NONE || self.current(h.open as usize))
    }

    /// The daemon that the head names has the cell whole, with every commit, or the bucket does.
    pub fn owner_holds_every_commit(&self) -> bool {
        let k = self.head.copy as usize;
        let c = &self.copies[k];
        let held =
            c.host != NONE && self.named(k) && c.whole && c.role != Role::Coming && self.current(k);
        let uploaded = self.head.life == Life::Persistent && self.bucket.through == self.answered;
        !self.head.life.live() || self.lost || held || uploaded
    }

    fn permute(&self, p: &[u8; HOSTS]) -> Self {
        let mut out = *self;
        out.head.own = self.head.own.remap(p);
        for c in &mut out.copies {
            if c.host != NONE {
                c.host = p[c.host as usize];
            }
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
    /// A VM attaches to the cell its daemon has in memory.
    Open(u8),
    Commit(u8),
    Close(u8),
    /// An upload lands, one begun before the cell was offered among them.
    Lands(u8),
    /// The daemon records that the bucket has what landed, and lets go of its files.
    Acknowledge(u8),
    /// The daemon writes a state of the cell.
    Record(u8),
    /// The daemon writes the head for a reason of its own.
    WriteHead(u8),
    /// The daemon closes a cell that the bucket has all of.
    Retire(u8),
    /// A plan to move the cell to a host, from the head as it is.
    Mint(u8),
    /// The source seals the cell, and answers its offer.
    Start(u8),
    /// The source ends its offer, to have the cell back.
    Withdraw(u8),
    /// The cell's daemon writes the head as it is, and hears no answer: a withdrawal, if it is offered.
    WriteLost(u8),
    LateWriteLands,
    /// A host, source or target, is asked to abort a plan.
    Abort(u8, u8),
    Receive(u8, u8),
    /// A receive on a host finds the copy that one before it staged, and moves with that.
    Resume(u8, u8),
    /// A copy round while the cell may be open: nothing checks what it brings.
    PreCopy(u8),
    Pull(u8),
    Move(u8),
    MoveLost(u8),
    LateMoveLands,
    ReceiveFails(u8),
    /// A receive whose plan is dead ends.
    ReceiveGivesUp(u8),
    /// A daemon finds that the head names the copy it staged.
    Settle(u8, u8),
    Sweep(u8, u8),
    SweepDrops(u8),
    Wait(u8, u8),
    WaitReturns(u8),
    Take(u8),
    Delete(u8),
    Abandon,
    /// A daemon crashes, and another starts.
    End(u8),
    /// A daemon begins to drain: it takes no more calls.
    Drain(u8),
    /// A draining daemon kills the plan that a copy it staged waits for, and drops the copy.
    Fence(u8, u8),
    /// A drained daemon exits.
    Exit(u8),
    Decommission(u8, u8),
}

impl HandoverModel {
    /// Whether host `h` may exit: nobody else has what it still does.
    fn may_exit(&self, s: &State, h: usize) -> bool {
        s.copies.iter().filter(|c| c.host as usize == h).all(|c| match c.role {
            Role::Coming => false,
            Role::Staged(_) => !self.rules.drain_fences_staged,
            Role::Cell if c.offer.is_some() => !self.rules.drain_withdraws,
            // Its VM was to move it before.
            Role::Cell => s.head.life != Life::Persistent || s.bucket.through == c.index.ver,
        })
    }

    /// What a daemon does with the cell that it has, `k`.
    fn cell_actions(&self, s: &State, h: usize, k: usize, actions: &mut Vec<Action>) {
        let (n, host, rules) = (h as u8, &s.hosts[h], &self.rules);
        let c = &s.copies[k];
        let offered = c.offer.is_some();
        let persistent = s.head.life == Life::Persistent;
        let named = s.named(k);
        if host.open == NONE {
            if s.left.opens > 0 && !host.draining && (!offered || !rules.reopen_bumps) {
                actions.push(Action::Open(n));
            }
            if named && s.left.deletes > 0 {
                actions.push(Action::Delete(n));
            }
        } else if host.open as usize == k {
            actions.push(Action::Close(n));
            if s.left.commits > 0 {
                actions.push(Action::Commit(n));
            }
        }
        if offered {
            actions.push(Action::Withdraw(n));
        }
        if persistent && named {
            if s.bucket.through < c.index.ver {
                actions.push(Action::Lands(n));
            }
            if c.index.acked < s.bucket.through && (!offered || !rules.offer_stops_acks) {
                actions.push(Action::Acknowledge(n));
            }
            if s.left.records > 0 && (!offered || !rules.offer_holds_lock) {
                actions.push(Action::Record(n));
            }
            if !offered && host.open == NONE && c.index.acked == c.index.ver {
                actions.push(Action::Retire(n));
            }
        }
        if named {
            if s.left.writes > 0 && (!offered || !rules.offer_holds_lock) {
                actions.push(Action::WriteHead(n));
            }
            if s.left.lost_writes > 0
                && s.late_write == 0
                && c.offer.is_none_or(|offer| offer.swaps == s.head.swaps)
            {
                actions.push(Action::WriteLost(n));
            }
        }
    }
}

impl Model for HandoverModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        let mut copies = [Copy::FREE; COPIES];
        copies[0] = Copy { host: 0, role: Role::Cell, whole: true, ..Copy::FREE };
        let state = |life| State {
            head: Head { life, own: Inc { host: 0, num: 0 }, copy: 0, swaps: 1 },
            bucket: Uploaded::default(),
            copies,
            plans: [Plan::FREE; PLANS],
            hosts: [Host::NEW; HOSTS],
            late: None,
            late_write: 0,
            answered: 0,
            lost: false,
            broken: Broken::default(),
            moves: 0,
            resumed: false,
            kept_after_refusal: false,
            left: self.budget,
        };
        match self.kinds {
            Kinds::Ephemeral => vec![state(Life::Ephemeral)],
            Kinds::Persistent => vec![state(Life::Persistent)],
            Kinds::Both => vec![state(Life::Ephemeral), state(Life::Persistent)],
        }
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        let rules = &self.rules;
        let head = &s.head;
        for h in 0..self.hosts {
            let (n, host, me) = (h as u8, &s.hosts[h], s.inc(h));
            let cell = s.cell_of(h);
            if let Some(k) = cell {
                self.cell_actions(s, h, k, actions);
            }
            for (g, p) in s.plans.iter().enumerate() {
                let g8 = g as u8;
                if !p.minted() {
                    continue;
                }
                if !host.draining
                    && p.src == me
                    && p.at_source(head)
                    && cell == Some(head.copy as usize)
                    && (p.agrees(head) || !rules.start_checks_plan)
                {
                    actions.push(Action::Start(g8));
                }
                if s.left.aborts > 0 && (p.src.host == n || p.tgt.host == n) && p.at_source(head) {
                    actions.push(Action::Abort(n, g8));
                }
                if s.left.receives > 0
                    && !host.draining
                    && host.receive == Receive::Idle
                    && p.may_move(head)
                    && (s.may_receive(h, p)
                        || (!rules.target_is_named && p.src != me && s.left.misroutes > 0))
                    && s.fresh().is_some()
                {
                    actions.push(Action::Receive(n, g8));
                    actions.extend((0..COPIES).filter_map(|k| {
                        let c = &s.copies[k];
                        let staged = p.offer.is_some_and(|offer| {
                            c.role == Role::Staged(offer.swaps) && c.index == offer.digest
                        });
                        let resumed = c.by == g8
                            && c.host == n
                            && p.offer.is_some()
                            && (staged || !rules.resume_checks_staged);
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
                    let from = &s.copies[p.copy as usize];
                    if from.host == p.src.host && s.runs(p.src) {
                        if p.offer.is_some() {
                            actions.push(Action::Pull(n));
                        } else if s.left.pre_copies > 0 {
                            actions.push(Action::PreCopy(n));
                        }
                    }
                }
                Receive::Staged { .. } => {
                    if !rules.target_not_decommissioned || !s.decommissioned(me) {
                        actions.push(Action::Move(n));
                        if s.left.lost_moves > 0 && s.late.is_none() {
                            actions.push(Action::MoveLost(n));
                        }
                    }
                }
            }
            if host.receive != Receive::Idle && s.left.errors > 0 {
                actions.push(Action::ReceiveFails(n));
            }
            if let Some((plan, _)) = host.receive.of()
                && !s.plans[plan as usize].may_move(head)
            {
                actions.push(Action::ReceiveGivesUp(n));
            }
            for k in 0..COPIES {
                let c = &s.copies[k];
                let k8 = k as u8;
                if c.host != n {
                    continue;
                }
                let bringing = host.receive.of().is_some_and(|(_, copy)| copy == k8);
                if matches!(c.role, Role::Staged(_)) && s.named(k) && !bringing {
                    actions.push(Action::Settle(n, k8));
                }
                if host.sweep == NONE && s.sweepable(k, rules) {
                    actions.push(Action::Sweep(n, k8));
                }
                if let Role::Staged(swaps) = c.role
                    && host.draining
                    && head.life.live()
                    && head.swaps == swaps
                {
                    actions.push(Action::Fence(n, k8));
                }
            }
            if host.sweep != NONE {
                actions.push(Action::SweepDrops(n));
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
            if head.life == Life::Persistent
                && s.left.takes > 0
                && !host.draining
                && host.receive == Receive::Idle
                && cell.is_none_or(|k| !s.named(k))
                && s.fresh().is_some()
            {
                actions.push(Action::Take(n));
            }
            if s.left.ends > 0 {
                actions.push(Action::End(n));
            }
            if host.draining {
                if self.may_exit(s, h) {
                    actions.push(Action::Exit(n));
                }
            } else if s.left.drains > 0 {
                actions.push(Action::Drain(n));
            }
            // An operator decommissions a daemon that is gone, or takes one that owns nothing for that.
            if s.left.decommissions > 0 {
                actions.extend(
                    (0..=me.num)
                        .map(|num| Inc { num, ..me })
                        .filter(|&of| !s.decommissioned(of) && (of != me || head.own != me))
                        .map(|of| Action::Decommission(n, of.num)),
                );
            }
        }
        if head.life.live()
            && s.left.plans > 0
            && s.plans.iter().any(|p| !p.minted())
            && s.runs(head.own)
        {
            actions.extend(
                (0..self.hosts)
                    .filter(|&t| t != head.own.host as usize && !s.hosts[t].draining)
                    .map(|t| Action::Mint(t as u8)),
            );
        }
        if head.life == Life::Ephemeral && s.decommissioned(head.own) {
            actions.push(Action::Abandon);
        }
        if s.late.is_some() {
            actions.push(Action::LateMoveLands);
        }
        if s.late_write != 0 {
            actions.push(Action::LateWriteLands);
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut s = *last;
        let rules = &self.rules;
        match action {
            Action::Open(h) => {
                spend(&mut s.left.opens);
                s.hosts[h as usize].open = last.cell_of(h as usize)? as u8;
            }
            Action::Commit(h) => {
                spend(&mut s.left.commits);
                let index = &mut s.copies[last.hosts[h as usize].open as usize].index;
                // A copy that lacks a commit never comes to hold them all.
                if index.ver == s.answered {
                    index.ver += 1;
                }
                s.answered += 1;
            }
            Action::Close(h) => s.hosts[h as usize].open = NONE,
            Action::Lands(h) => s.bucket.through = s.copies[last.cell_of(h as usize)?].index.ver,
            Action::Acknowledge(h) => {
                s.copies[last.cell_of(h as usize)?].index.acked = s.bucket.through;
            }
            Action::Record(h) => {
                spend(&mut s.left.records);
                s.bucket.states += 1;
                s.copies[last.cell_of(h as usize)?].index.states = s.bucket.states;
            }
            Action::WriteHead(_) => {
                spend(&mut s.left.writes);
                s.write_head();
            }
            Action::Retire(h) => s.drop_copy(last.cell_of(h as usize)?),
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
            // By any plan that the head agrees with, another's offer of the same head standing or not:
            // one move of it lands at most, and what ends the one offer ends the other.
            Action::Start(g) => {
                let h = last.plans[g as usize].src.host as usize;
                if rules.offer_seals {
                    s.hosts[h].open = NONE;
                }
                let c = &mut s.copies[last.head.copy as usize];
                let standing = c.offer.filter(|offer| offer.swaps == last.head.swaps);
                let made = Offer { swaps: last.head.swaps, digest: c.index };
                c.offer = Some(standing.unwrap_or(made));
                s.plans[g as usize].offer = c.offer;
                if s == *last {
                    return None;
                }
            }
            Action::Withdraw(h) => s.withdraw(last.cell_of(h as usize)?, rules),
            Action::WriteLost(h) => {
                spend(&mut s.left.lost_writes);
                s.late_write = s.head.swaps;
                if !rules.lost_withdrawal_rereads {
                    s.copies[last.cell_of(h as usize)?].offer = None;
                }
            }
            Action::LateWriteLands => {
                s.late_write = 0;
                if s.head.life.live() && s.head.swaps == last.late_write {
                    s.write_head();
                }
            }
            Action::Abort(h, g) => {
                spend(&mut s.left.aborts);
                let p = last.plans[g as usize];
                let k = p.copy as usize;
                let offered = s.copies[k].host == h && s.copies[k].offer.is_some();
                if offered {
                    s.withdraw(k, rules);
                }
                if p.may_move(&s.head) && (offered || rules.abort_writes_head) {
                    s.write_head();
                }
                s.plans[g as usize].aborted = true;
            }
            Action::Receive(t, g) => {
                spend(&mut s.left.receives);
                if !last.may_receive(t as usize, &last.plans[g as usize]) {
                    spend(&mut s.left.misroutes);
                }
                let k = s
                    .copies
                    .iter()
                    .position(|c| !rules.fresh_copy && c.host == t && c.by == g)
                    .or_else(|| s.fresh())?;
                s.copies[k] = Copy { host: t, by: g, ..Copy::FREE };
                s.hosts[t as usize].receive = Receive::Pulling { plan: g, copy: k as u8 };
            }
            Action::Resume(t, k) => {
                spend(&mut s.left.receives);
                let c = &mut s.copies[k as usize];
                // Its role already, unless anything there is taken for staged.
                c.role = Role::Staged(s.plans[c.by as usize].offer?.swaps);
                s.hosts[t as usize].receive = Receive::Staged { plan: c.by, copy: k };
                s.resumed = true;
            }
            Action::PreCopy(t) => {
                spend(&mut s.left.pre_copies);
                let Receive::Pulling { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                let from = s.copies[s.plans[plan as usize].copy as usize];
                let c = &mut s.copies[copy as usize];
                (c.index, c.whole) = (from.index, from.whole);
            }
            Action::Pull(t) => {
                let Receive::Pulling { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                let p = s.plans[plan as usize];
                let (from, offer) = (s.copies[p.copy as usize], p.offer?);
                let c = &mut s.copies[copy as usize];
                // Dropped by a sweep as it came, its files go on into a directory that is gone.
                let swept = c.host == NONE;
                // Without the check, taken for the whole copy, as the pre-copy left it.
                let unchecked = !rules.digest_checked && c.whole;
                // Nothing here relies on the source to refuse: it may have the cell back.
                if !unchecked && from.index != offer.digest {
                    s.receiving_ends(t as usize, rules);
                    return Some(s);
                }
                if !unchecked {
                    (c.index, c.whole) = (from.index, from.whole && !swept);
                }
                (c.host, c.by, c.role) = (t, plan, Role::Staged(offer.swaps));
                s.hosts[t as usize].receive = Receive::Staged { plan, copy };
            }
            Action::Move(t) => {
                let Receive::Staged { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                let sent = last.sent(t as usize, plan, copy)?;
                if s.land(sent, false, rules) {
                    s.copies[copy as usize].role = Role::Cell;
                }
                s.receiving_ends(t as usize, rules);
            }
            Action::MoveLost(t) => {
                let Receive::Staged { plan, copy } = s.hosts[t as usize].receive else {
                    return None;
                };
                spend(&mut s.left.lost_moves);
                s.late = Some(last.sent(t as usize, plan, copy)?);
                s.receiving_ends(t as usize, rules);
            }
            Action::LateMoveLands => {
                let sent = s.late.take()?;
                s.land(sent, true, rules);
            }
            Action::ReceiveFails(t) => {
                spend(&mut s.left.errors);
                s.receiving_ends(t as usize, rules);
            }
            Action::ReceiveGivesUp(t) => s.receiving_ends(t as usize, rules),
            Action::Settle(_, k) => s.copies[k as usize].role = Role::Cell,
            Action::Sweep(h, k) => match self.slow_sweep {
                true => s.hosts[h as usize].sweep = k,
                false => s.drop_copy(k as usize),
            },
            Action::SweepDrops(h) => {
                let k = s.hosts[h as usize].sweep as usize;
                s.hosts[h as usize].sweep = NONE;
                // Withdrawn since, it is gone already.
                if s.copies[k].host == h {
                    s.drop_copy(k);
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
            Action::Take(h) => {
                spend(&mut s.left.takes);
                let k = s.fresh()?;
                // The epoch fences the writer before it (`bucket`'s model), which drops its copy. One
                // that is offered goes only once its source asks for it.
                for of in 0..COPIES {
                    if s.copies[of].role == Role::Cell
                        && s.copies[of].host != NONE
                        && s.copies[of].offer.is_none()
                    {
                        s.drop_copy(of);
                    }
                }
                // What a daemon that crashed alone had is lost; of one that runs, this is its manager's
                // word that the cell goes on from the bucket.
                let Uploaded { through, states } = s.bucket;
                s.copies[k] = Copy {
                    host: h,
                    role: Role::Cell,
                    index: Index { ver: through, acked: through, states },
                    whole: true,
                    ..Copy::FREE
                };
                (s.answered, s.lost) = (through, false);
                let (own, swaps) = (s.inc(h as usize), s.head.swaps + 1);
                s.head = Head { own, copy: k as u8, swaps, ..s.head };
            }
            Action::Delete(h) => {
                spend(&mut s.left.deletes);
                s.head.life = Life::Ended;
                s.write_head();
                s.drop_copy(last.cell_of(h as usize)?);
            }
            Action::Abandon => {
                s.head.life = Life::Abandoned;
                s.write_head();
            }
            Action::End(h) => {
                spend(&mut s.left.ends);
                s.lost |= last.owns(h as usize);
                s.end(h as usize, rules);
            }
            Action::Drain(h) => {
                spend(&mut s.left.drains);
                s.receiving_ends(h as usize, rules);
                let host = &mut s.hosts[h as usize];
                (host.draining, host.open, host.wait, host.woken) = (true, NONE, NONE, false);
            }
            Action::Fence(_, k) => {
                s.write_head();
                s.drop_copy(k as usize);
            }
            Action::Exit(h) => {
                // An ephemeral cell that its VM didn't move in time ends with its daemon.
                s.lost |= last.owns(h as usize) && s.head.life == Life::Ephemeral;
                s.hosts[h as usize].drained |= 1 << last.hosts[h as usize].inc;
                s.end(h as usize, rules);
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
    const UPLOADED: HandoverModel = HandoverModel::UPLOADED;
    const LOST: HandoverModel = HandoverModel::LOST;
    const ALL: Rules = Rules::ALL;
    let owner: (&str, Holds) = ("OwnerHoldsEveryCommit", |_, s| s.owner_holds_every_commit());
    let writer: (&str, Holds) = ("OneWriter", |_, s| s.one_writer());
    let abort: (&str, Holds) = ("AbortIsFinal", |_, s| !s.broken.abort_is_final);
    let named: (&str, Holds) = ("MovedToNamedHost", |_, s| !s.broken.moved_to_named);
    let dead: (&str, Holds) = ("NoMoveByDecommissioned", |_, s| !s.broken.moved_by_decommissioned);
    let answers: (&str, Holds) = ("AnswersOwnMoveAlone", |m, s| s.answers_own_move_alone(&m.rules));
    let all: [(&str, HandoverModel, Rules, (&'static str, Holds)); 21] = [
        ("CommitsWhileOffered", ONCE, Rules { offer_seals: false, ..ALL }, owner),
        ("RecordsWhileOffered", UPLOADED, Rules { offer_holds_lock: false, ..ALL }, owner),
        ("StartsDeadPlan", ONCE, Rules { start_checks_plan: false, ..ALL }, abort),
        ("NoReopenBump", ONCE, Rules { reopen_bumps: false, ..ALL }, owner),
        ("RefusedTakenForLeft", ONCE, Rules { refused_rereads: false, ..ALL }, owner),
        ("LostTakenForDone", ONCE, Rules { lost_withdrawal_rereads: false, ..ALL }, owner),
        ("ServesWhatLeft", ONCE, Rules { left_is_dropped: false, ..ALL }, writer),
        ("AbortsUnwritten", ONCE, Rules { abort_writes_head: false, ..ALL }, abort),
        ("CopyNamedByPlan", ONCE, Rules { fresh_copy: false, ..ALL }, owner),
        ("NoDigestCheck", ONCE, Rules { digest_checked: false, ..ALL }, owner),
        ("ResumesPartial", ONCE, Rules { resume_checks_staged: false, ..ALL }, owner),
        ("ResumesAnEndedDaemons", UPLOADED, Rules { staged_is_its_daemons: false, ..ALL }, owner),
        ("NoTargetCheck", HandoverModel::THIRD, Rules { target_is_named: false, ..ALL }, named),
        ("NoTombstoneCheck", LOST, Rules { target_not_decommissioned: false, ..ALL }, dead),
        ("MoveIgnoresSwaps", ONCE, Rules { move_checks_swaps: false, ..ALL }, owner),
        ("SweepsNamedCopy", ONCE, Rules { sweep_spares_named: false, ..ALL }, owner),
        ("SweepsBeforeLateMove", ONCE, Rules { sweep_waits_for_plan: false, ..ALL }, owner),
        ("SweepsBesideReceive", ONCE, Rules { sweep_spares_coming: false, ..ALL }, owner),
        ("DrainLeavesStaged", LOST, Rules { drain_fences_staged: false, ..ALL }, owner),
        ("DrainLeavesOffer", LOST, Rules { drain_withdraws: false, ..ALL }, owner),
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

/// A VM has the cell open on host `h`, with something in it.
fn serves(s: &State, h: usize) -> bool {
    s.hosts[h].open != NONE && s.answered > 0
}

fn witnesses(threads: usize) {
    let reaches = |label: &'static str, model, witness: Holds| {
        check_reaches(&format!("handover/Reaches{label}"), model, label, witness, threads);
    };
    reaches("Return", HandoverModel::RETURN, |_, s| {
        s.moves >= 2 && s.head.own.host == 0 && serves(s, 0)
    });
    reaches("AbortedThenMoved", HandoverModel::RETURN, |_, s| {
        s.moves > 0 && s.plans[0].aborted && s.plans[1].used
    });
    reaches("LateMoveLands", HandoverModel::ONCE, |_, s| {
        // One that is answered makes the copy the cell in the same step.
        s.named(s.head.copy as usize)
            && matches!(s.copies[s.head.copy as usize].role, Role::Staged(_))
    });
    reaches("StagedThenResumed", HandoverModel::ONCE, |_, s| {
        s.moves > 0 && s.resumed && serves(s, 1)
    });
    reaches("MovedOnceItsSourceEnded", HandoverModel::ONCE, |_, s| {
        s.hosts[0].inc > 0 && s.head.own.host == 1 && serves(s, 1)
    });
    // A move of the one receive there was, which its daemon's end lost with what the source has whole.
    reaches("LateMoveToAnEndedDaemon", HandoverModel::ONCE, |m, s| {
        let offered = |c: &Copy| c.offer.is_some() && c.whole && c.index.ver == s.answered;
        s.lost
            && s.moves > 0
            && s.answered > 0
            && s.left.lost_moves == 0
            && s.left.receives + 1 == m.budget.receives
            && s.copies.iter().any(offered)
    });
    reaches("LateWriteThenKept", HandoverModel::ONCE, |m, s| {
        s.kept_after_refusal
            && s.left.aborts == m.budget.aborts
            && s.left.lost_writes == 0
            && serves(s, 0)
    });
    reaches("TargetDrainedThenKept", HandoverModel::LOST, |m, s| {
        s.kept_after_refusal
            && s.left.aborts == m.budget.aborts
            && s.hosts[1].drained != 0
            && serves(s, 0)
    });
    reaches("DrainedUploaded", HandoverModel::LOST, |_, s| {
        s.hosts[0].drained != 0 && s.answered > 0 && s.moves == 0 && !s.lost
    });
    reaches("MovedHalfUploaded", HandoverModel::UPLOADED, |_, s| {
        // As the offer that it moved by says, which the source hasn't dropped yet.
        let half = |Index { ver, acked, states }| 0 < acked && acked < ver && states > 0;
        serves(s, 1) && s.copies.iter().any(|c| c.offer.is_some_and(|offer| half(offer.digest)))
    });
    reaches("TakenFromOffer", HandoverModel::LIFECYCLE, |_, s| {
        let left = |k: usize| s.copies[k].offer.is_some() && !s.named(k);
        s.left.takes == 0 && s.moves == 0 && (0..COPIES).any(left)
    });
    reaches("AnsweredOnceOpen", HandoverModel::ONCE, |m, s| {
        s.answers_moved(1, 0, &m.rules) && s.hosts[1].open != NONE && s.answered > 1
    });
}

/// What each daemon does of its own, and the collector: none of it waits for ever. A move or a write
/// whose answer was lost may never land.
fn daemons() -> Fairness<State, Action> {
    let mut fair = Fairness::new().wf(|_, a| matches!(a, Action::Abandon));
    for h in 0..2u8 {
        fair = fair
            .wf(move |_, a| matches!(a, Action::Pull(t) | Action::Move(t) if *t == h))
            .wf(move |_, a| *a == Action::ReceiveGivesUp(h))
            .wf(move |_, a| matches!(a, Action::Settle(t, _) if *t == h))
            .wf(move |_, a| *a == Action::WaitReturns(h));
        for k in 0..COPIES as u8 {
            fair = fair.sf(move |_, a| *a == Action::Sweep(h, k));
        }
    }
    fair
}

/// A client asks again and again: for the offer, and for the receive.
fn persistent_client() -> Fairness<State, Action> {
    daemons()
        .sf(|_, a| matches!(a, Action::Start(_)))
        .sf(|_, a| matches!(a, Action::Receive(..) | Action::Resume(..)))
}

/// What a daemon does to end as a drain has it, its uploads among that; `fences` whether it writes the
/// head of a cell it staged.
fn drain(fences: bool) -> Fairness<State, Action> {
    let mut fair = daemons();
    for h in 0..2u8 {
        fair = fair
            .wf(move |_, a| *a == Action::Lands(h))
            .wf(move |s, a| *a == Action::Withdraw(h) && s.hosts[h as usize].draining)
            .wf(move |_, a| fences && matches!(a, Action::Fence(t, _) if *t == h))
            .wf(move |_, a| *a == Action::Exit(h));
    }
    fair
}

fn liveness() {
    const RETRIED: HandoverModel = HandoverModel::RETRIED;
    let waits = |s: &State| s.hosts.iter().any(|h| h.wait != NONE);
    let over = |s: &State| {
        s.hosts.iter().any(|h| h.wait != NONE && !s.plans[h.wait as usize].agrees(&s.head))
    };
    let leftover = |s: &State, k: usize| s.copies[k].host != NONE && s.sweepable(k, &Rules::ALL);

    let graph = StateGraph::build(&RETRIED, &persistent_client());
    // A plan that nobody aborts moves the cell, whatever lost answer came between, while there are both
    // daemons to do it. One of them gone, whoever asked for the move aborts it.
    let started = |s: &State| {
        let p = &s.plans[0];
        p.offer.is_some()
            && p.may_move(&s.head)
            && s.runs(p.src)
            && s.may_receive(p.tgt.host as usize, p)
    };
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
        budget: Budget { ends: 0, lost_moves: 0, errors: 0, ..RETRIED.budget },
        ..RETRIED
    };
    let once = StateGraph::build(&small, &daemons());
    assert!(once.check_leads_to(started, move |s| !started(s)).violated);
    let without =
        |rules| StateGraph::build(&HandoverModel { rules, ..small }, &persistent_client());
    let deaf = without(Rules { wait_rereads: false, ..Rules::ALL });
    assert!(
        deaf.check_leads_to(over, move |s| !waits(s)).violated,
        "mutation handover/WaitsForReceive must violate WaitReturns"
    );
    // The digest that the source gave is of an index that it changed since: no pull ever has it.
    let acks = without(Rules { offer_stops_acks: false, ..Rules::ALL });
    assert!(
        acks.check_leads_to(started, move |s| !started(s)).violated,
        "mutation handover/AcknowledgesWhileOffered must violate PlanDecided"
    );

    // A drain ends by what its own daemon does, whatever became of the other.
    let drains = |h: usize| move |s: &State| s.hosts[h].draining;
    let graph = StateGraph::build(&HandoverModel::DRAINED, &drain(true));
    for h in 0..2 {
        let result = graph.check_leads_to(drains(h), move |s| !drains(h)(s));
        assert!(!result.violated, "handover: a drain must end");
    }
    let waits = StateGraph::build(&HandoverModel::DRAINED, &drain(false));
    assert!(
        waits.check_leads_to(drains(1), move |s| !drains(1)(s)).violated,
        "mutation handover/DrainWaitsForSource must violate DrainEnds"
    );
}

pub fn run_all(threads: usize) {
    for model in [
        HandoverModel::ONCE,
        HandoverModel::UPLOADED,
        HandoverModel::THIRD,
        HandoverModel::LOST,
        HandoverModel::LIFECYCLE,
        HandoverModel::RETURN,
        HandoverModel::DRAINED,
        HandoverModel::RETRIED,
    ] {
        check_intact_sym(model, threads);
    }
    mutations(threads);
    witnesses(threads);
    liveness();
}
