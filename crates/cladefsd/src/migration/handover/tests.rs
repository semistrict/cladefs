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
    CellIsMemory,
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

const BROKEN: [Broken; 17] = [
    Broken::Missing,
    Broken::NoCells,
    Broken::TwoCells,
    Broken::ShortSecret,
    Broken::LongSecret,
    Broken::ZeroSecret,
    Broken::ZeroCell,
    Broken::CellIsMemory,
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
    // The cell and the memory cell differ, in either order.
    (secret, number(), cell, rising(), any::<bool>(), any::<bool>()).prop_map(
        |(secret, tenant, cell, (low, high), above, memory)| {
            let (id, other) = if above { (high, low) } else { (low, high) };
            CellHandover {
                secret: secret.to_vec(),
                tenant,
                cells: vec![HandoverCell { cell: id, ..cell }],
                source_memory_cell: if memory { other } else { 0 },
            }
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
            plan.source_memory_cell = 0;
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
        Broken::CellIsMemory => {
            plan.source_memory_cell = cell.cell;
            cell
        }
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
        let memory = (plan.source_memory_cell != 0)
            .then_some(CellId { tenant: plan.tenant, id: plan.source_memory_cell });
        prop_assert_eq!(decoded.memory, memory);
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
