// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use crate::control::proto::HandoverCell;
use proptest::prelude::*;

/// One way for a plan to mean nothing, whatever the rest of it says.
#[derive(Clone, Copy, Debug)]
enum Broken {
    Missing,
    NoCells,
    TwoCells,
    ShortSecret,
    LongSecret,
    ZeroSecret,
    ZeroCell,
    NoSourceToken,
    TokenNotAfterSource,
    TokenBeforeSource,
    CommitsOfNoWriter,
    NoSourceIncarnation,
    NoTargetIncarnation,
    SameIncarnation,
    SourceTokenOfEphemeral,
    TargetTokenOfEphemeral,
}

const BROKEN: [Broken; 16] = [
    Broken::Missing,
    Broken::NoCells,
    Broken::TwoCells,
    Broken::ShortSecret,
    Broken::LongSecret,
    Broken::ZeroSecret,
    Broken::ZeroCell,
    Broken::NoSourceToken,
    Broken::TokenNotAfterSource,
    Broken::TokenBeforeSource,
    Broken::CommitsOfNoWriter,
    Broken::NoSourceIncarnation,
    Broken::NoTargetIncarnation,
    Broken::SameIncarnation,
    Broken::SourceTokenOfEphemeral,
    Broken::TargetTokenOfEphemeral,
];

/// A number a sender may put anywhere: the edges as often as the rest.
fn number() -> impl Strategy<Value = u64> {
    prop_oneof![Just(0), Just(1), Just(u64::MAX - 1), Just(u64::MAX), any::<u64>()]
}

/// Two numbers past 0, the first the lower.
fn rising() -> impl Strategy<Value = (u64, u64)> {
    prop_oneof![
        Just((1, 2)),
        Just((1, u64::MAX)),
        Just((u64::MAX - 1, u64::MAX)),
        (1..u64::MAX).prop_flat_map(|low| (Just(low), low + 1..=u64::MAX)),
    ]
}

fn persistent() -> impl Strategy<Value = HandoverCell> {
    (rising(), number(), number()).prop_map(|((source_token, target_token), committed, epoch)| {
        HandoverCell {
            source_token,
            target_token,
            committed,
            // Commits have a writer.
            writer_epoch: if committed == 0 { epoch } else { epoch.max(1) },
            ..Default::default()
        }
    })
}

fn ephemeral() -> impl Strategy<Value = HandoverCell> {
    (rising(), any::<bool>(), number(), number()).prop_map(
        |((low, high), back, committed, writer_epoch)| HandoverCell {
            // Incarnations differ, in either order.
            source_incarnation: if back { high } else { low },
            target_incarnation: if back { low } else { high },
            committed,
            writer_epoch,
            ..Default::default()
        },
    )
}

/// A plan as a manager makes them.
fn plans() -> impl Strategy<Value = CellHandover> {
    let secret = prop_oneof![
        Just([1; 32]),
        Just(std::array::from_fn(|at| u8::from(at == 31))),
        any::<[u8; 32]>().prop_map(|mut secret| {
            secret[0] |= 1;
            secret
        }),
    ];
    let cell = prop_oneof![persistent(), ephemeral()];
    (secret, number(), cell, rising(), any::<bool>()).prop_map(
        |(secret, tenant, cell, (low, high), above)| CellHandover {
            secret: secret.to_vec(),
            tenant,
            cells: vec![HandoverCell { cell: if above { high } else { low }, ..cell }],
        },
    )
}

/// `plan` as `broken` leaves it.
fn broken(mut plan: CellHandover, broken: Broken) -> Option<CellHandover> {
    let cell = plan.cells[0];
    let persistent = HandoverCell {
        cell: cell.cell,
        source_token: 7,
        target_token: 8,
        committed: 1,
        writer_epoch: 1,
        ..Default::default()
    };
    let ephemeral = HandoverCell {
        cell: cell.cell,
        source_incarnation: 7,
        target_incarnation: 8,
        ..Default::default()
    };
    let cell = match broken {
        Broken::Missing => return None,
        Broken::NoCells => {
            plan.cells.clear();
            return Some(plan);
        }
        Broken::TwoCells => {
            // Each well-formed.
            plan.cells = [1, 2].map(|id| HandoverCell { cell: id, ..cell }).to_vec();
            return Some(plan);
        }
        Broken::ShortSecret => {
            plan.secret.truncate(31);
            cell
        }
        Broken::LongSecret => {
            plan.secret.push(1);
            cell
        }
        Broken::ZeroSecret => {
            plan.secret.fill(0);
            cell
        }
        Broken::ZeroCell => HandoverCell { cell: 0, ..cell },
        Broken::NoSourceToken => HandoverCell { source_token: 0, ..persistent },
        Broken::TokenNotAfterSource => HandoverCell { target_token: 7, ..persistent },
        Broken::TokenBeforeSource => HandoverCell { target_token: 6, ..persistent },
        Broken::CommitsOfNoWriter => HandoverCell { writer_epoch: 0, ..persistent },
        Broken::NoSourceIncarnation => HandoverCell { source_incarnation: 0, ..ephemeral },
        Broken::NoTargetIncarnation => HandoverCell { target_incarnation: 0, ..ephemeral },
        Broken::SameIncarnation => HandoverCell { target_incarnation: 7, ..ephemeral },
        Broken::SourceTokenOfEphemeral => HandoverCell { source_token: 1, ..ephemeral },
        Broken::TargetTokenOfEphemeral => HandoverCell { target_token: 1, ..ephemeral },
    };
    plan.cells = vec![cell];
    Some(plan)
}

proptest! {
    /// A peer or the control API may send any plan: one a manager can make decodes to what it
    /// says, whatever its numbers, and one with a single thing wrong is refused (`EINVAL`), before
    /// anything acts on it.
    #[test]
    fn a_plan_decodes_to_what_it_says_or_is_refused(
        plan in plans(),
        breaking in prop::sample::select(BROKEN.to_vec()),
    ) {
        let decoded = Plan::decode(Some(&plan));
        prop_assert!(decoded.is_ok(), "refused {plan:?}");
        let decoded = decoded.unwrap();
        let said = plan.cells[0];
        prop_assert_eq!(decoded.cell, CellId { tenant: plan.tenant, id: said.cell });
        prop_assert_eq!(decoded.committed, said.committed);
        prop_assert_eq!(decoded.writer_epoch, said.writer_epoch);
        let (tokens, incarnations) = match decoded.mode {
            Mode::Persistent { source_token, target_token } => {
                ((source_token, target_token), (0, 0))
            }
            Mode::Ephemeral { source_inc, target_inc } => ((0, 0), (source_inc, target_inc)),
        };
        prop_assert_eq!(tokens, (said.source_token, said.target_token));
        prop_assert_eq!(incarnations, (said.source_incarnation, said.target_incarnation));

        let plan = broken(plan, breaking);
        let refused = Plan::decode(plan.as_ref()).err();
        prop_assert!(refused.is_some(), "accepted {breaking:?}: {plan:?}");
        prop_assert_eq!(crate::control::errno(&refused.unwrap()), Some(Errno::EINVAL));
    }
}

/// A hand-over of `cell` by `mode`.
fn plan(cell: CellId, mode: Mode) -> Plan {
    let (live, key, id) = ([0; 32], [0; 32], [0; 32]);
    Plan { live, key, id, cell, mode, committed: 0, writer_epoch: 0 }
}

/// The directory that the head names is on a disk that couldn't be read, or was looked at: an
/// abort says that the cell stays only in the second case, whatever a spent offer in another of
/// its directories says. The move of an offer it didn't see may land yet.
#[test]
fn an_abort_says_nothing_of_a_directory_it_did_not_see() {
    const HERE: u64 = 5;
    let cell = CellId { tenant: 0, id: 9 };
    let copy = |copy, state| CellCopy {
        path: cladefs_core::copies::path(Path::new("/cells"), cell, copy),
        state,
    };
    let ephemeral = Mode::Ephemeral { source_inc: HERE, target_inc: 6 };
    let persistent = Mode::Persistent { source_token: 10, target_token: 12 };
    for (mode, owner) in [(ephemeral, Some(HERE)), (persistent, None)] {
        let p = plan(cell, mode);
        let head = Head { copy: Some(70), ephemeral_owner: owner, token: 10, ..Head::default() };
        for spent in [false, true] {
            let left = copy(80, CopyState::Offered);
            let blind = Looked { copies: vec![left.clone()], whole: false, spent };
            assert_eq!(blind.left(&p, &head, HERE), None, "spent: {spent}");
            let copies = vec![left, copy(70, CopyState::Cell)];
            let seen = Looked { copies, whole: false, spent };
            assert_eq!(seen.left(&p, &head, HERE), Some(false), "spent: {spent}");
        }
    }
}

/// The plan's target was given up, and another hand-over moved the cell to the same machine, by
/// then another incarnation's host, which has its directory: an abort of the plan asked there
/// says that the cell left its source.
#[test]
fn an_abort_where_another_move_took_the_cell_says_that_it_left() {
    const HERE: u64 = 8;
    let cell = CellId { tenant: 0, id: 9 };
    let mode = Mode::Ephemeral { source_inc: 5, target_inc: 6 };
    let p = plan(cell, mode);
    let head = Head { copy: Some(70), ephemeral_owner: Some(HERE), ..Head::default() };
    let path = cladefs_core::copies::path(Path::new("/cells"), cell, 70);
    let copies = vec![CellCopy { path, state: CopyState::Cell }];
    let looked = Looked { copies, whole: true, spent: false };
    assert_eq!(looked.left(&p, &head, HERE), Some(true));
}

/// A persistent cell moved to its target and then shredded or reopened at a newer token, still
/// in its directory on that target: a late abort asked of the target must say that it left its
/// source (`Some(true)`), never mistaking the target's copy for the source's.
#[test]
fn a_late_abort_on_a_persistent_target_says_the_cell_left_when_shredded_or_reopened() {
    const TARGET: u64 = 8;
    let cell = CellId { tenant: 0, id: 9 };
    let mode = Mode::Persistent { source_token: 10, target_token: 12 };
    let p = plan(cell, mode);
    let target_copy = p.copy_of(70 << 32);
    let path = cladefs_core::copies::path(Path::new("/cells"), cell, target_copy);
    let copies = vec![CellCopy { path, state: CopyState::Cell }];
    let looked = Looked { copies, whole: true, spent: false };

    let shredded_at_target =
        Head { copy: Some(target_copy), token: 12, shredded: true, ..Head::default() };
    assert_eq!(looked.left(&p, &shredded_at_target, TARGET), Some(true));

    let reopened_at_target = Head { copy: Some(target_copy), token: 15, ..Head::default() };
    assert_eq!(looked.left(&p, &reopened_at_target, TARGET), Some(true));

    // Still on the source's own directory (not drawn for `p`), even at an intervening token:
    // asking the host that still holds that copy says it did not leave.
    let source_path = cladefs_core::copies::path(Path::new("/cells"), cell, 70);
    let on_source = Looked {
        copies: vec![CellCopy { path: source_path, state: CopyState::Cell }],
        whole: true,
        spent: false,
    };
    let taken_on_source = Head { copy: Some(70), token: 11, ..Head::default() };
    assert_eq!(on_source.left(&p, &taken_on_source, TARGET), Some(false));

    let shredded_at_source =
        Head { copy: Some(70), token: 10, shredded: true, ..Head::default() };
    assert_eq!(on_source.left(&p, &shredded_at_source, TARGET), Some(false));

    // Also on an ephemeral cell shredded while still owned by its source.
    let eph = plan(cell, Mode::Ephemeral { source_inc: 5, target_inc: TARGET });
    let eph_shredded_at_source = Head {
        copy: Some(70),
        ephemeral_owner: Some(5),
        shredded: true,
        ..Head::default()
    };
    let elsewhere = Looked { copies: Vec::new(), whole: true, spent: false };
    assert_eq!(elsewhere.left(&eph, &eph_shredded_at_source, TARGET), Some(false));
}

/// Even if an independently drawn source directory ID happens to collide with `Plan::copy_of`
/// (1-in-2^32), definitive source ownership (`token < target_token` or `ephemeral_owner ==
/// source_inc`) must never be overridden into `Some(true)` (`EEXIST`).
#[test]
fn a_colliding_source_copy_tag_never_overrides_source_ownership() {
    const SOURCE: u64 = 5;
    let cell = CellId { tenant: 0, id: 9 };
    let persistent = plan(cell, Mode::Persistent { source_token: 10, target_token: 12 });
    let ephemeral = plan(cell, Mode::Ephemeral { source_inc: SOURCE, target_inc: 6 });

    for (p, owner) in [(&persistent, None), (&ephemeral, Some(SOURCE))] {
        let colliding = p.copy_of(70 << 32);
        assert!(p.is_copy(colliding));
        let head = Head { copy: Some(colliding), ephemeral_owner: owner, token: 10, ..Head::default() };

        // Unlisted disk on source: must stay `None` (`EIO`), never `Some(true)`.
        let blind = Looked { copies: Vec::new(), whole: false, spent: false };
        assert_eq!(blind.left(p, &head, SOURCE), None);

        // Source directory visible with no standing offer: must be `Some(false)`.
        let path = cladefs_core::copies::path(Path::new("/cells"), cell, colliding);
        let seen = Looked {
            copies: vec![CellCopy { path, state: CopyState::Cell }],
            whole: false,
            spent: false,
        };
        assert_eq!(seen.left(p, &head, SOURCE), Some(false));
    }
}
