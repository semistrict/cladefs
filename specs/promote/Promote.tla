----------------------------- MODULE Promote -----------------------------
(***************************************************************************)
(* Copyright 2026 The cladefs Authors. All rights reserved.                  *)
(* Use of this source code is governed by a BSD-style license that can be *)
(* found in the LICENSE file.                                              *)
(*                                                                         *)
(* Storage v11 / bucket layout 43 promotion of an ephemeral cell:          *)
(* An ephemeral fork starts with `<child>head` (`ephemeral_owner = 1`)     *)
(* and ONE permanent `<parent>refs/<at>/<child>` (`cref = TRUE`) written   *)
(* at fork and never moved or retired on migration or promotion.           *)
(* Promotion stages `<child>head` in 1 CAS (`ephemeral_owner -> promoting`) *)
(* refusing any pending `Transfer`, marks `PROMOTING_MARKER`, uploads      *)
(* delta extents and swaps `<child>head` to `uploaded` (`promoting = None`),*)
(* and flips the local directory to bucket-backed.                         *)
(*                                                                         *)
(* Rules (each with a failing `No*.cfg` mutation under                     *)
(* `specs/promote/mutations/`):                                            *)
(* - markerBeforeUpload: write `PROMOTING_MARKER` before swapping `<child>`*)
(*   head so a crash between swap and flip cannot lose post-crash commits  *)
(*   (NoMarkerBeforeUpload).                                               *)
(* - uploadBeforeFlip: swap `<child>head` with all commits before flipping *)
(*   the local directory to bucket-backed (NoUploadBeforeFlip).            *)
(* - incarnationMatch: `collector::abandon` only abandons `<child>head`    *)
(*   when its own `ephemeral_owner`/`promoting` incarnation is             *)
(*   decommissioned (NoIncarnationMatch).                                  *)
(* - transferHeadOnMigrate: live handover updates `head_inc` to the target *)
(*   incarnation in the `Transfer::Accept` CAS (NoTransferHeadOnMigrate).  *)
(* - refusePromoteDuringTransfer: `promote_ephemeral` refuses when         *)
(*   `head.transfer.is_some()` (NoRefusePromoteDuringTransfer).            *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    MaxCommits,     \* maximum commits before promotion
    MaxCrashes,     \* maximum daemon crashes
    MaxLosses,      \* maximum disk losses
    MaxPasses,      \* maximum collector passes
    Rules           \* rules enabled (AllRules except in mutations)

AllRules == {
    "markerBeforeUpload",
    "uploadBeforeFlip",
    "incarnationMatch",
    "transferHeadOnMigrate",
    "refusePromoteDuringTransfer"
}

ASSUME Rules \subseteq AllRules

LocalStates == {"ephemeral", "committing", "uploaded", "bucket", "lost"}
HeadStates  == {"ephemeral", "promoting", "uploaded", "deleted"}
XferStates  == {"none", "pending"}

VARIABLES
    named,      \* parent head still names the forked version
    data,       \* parent version's data is whole in the bucket
    cref,       \* permanent `<parent>refs/<at>/<child>` exists in bucket
    decomm,     \* set of decommissioned incarnations
    inc,        \* host's current incarnation (starts at 1)
    phase,      \* host daemon: "serving" | "down"
    lst,        \* local state of the cell on host
    llog,       \* commits committed locally on the ephemeral cell
    told,       \* commits told Local to the guest
    head,       \* `<child>head` state: "ephemeral" | "promoting" | "uploaded" | "deleted"
    head_inc,   \* `ephemeral_owner` / `promoting` incarnation (0 when uploaded/deleted)
    xfer,       \* `head.transfer`: "none" | "pending"
    xfer_inc,   \* `head.transfer.target_incarnation` (0 when none)
    hlog,       \* commits acknowledged in `<child>head`
    gphase,     \* collector pass over parent: "idle" | "read" | "listed"
    gnamed,     \* parent head named version when pass read it
    grefs,      \* permanent clone ref existed when pass listed
    passes, crashes, losses, migrations, transferred

vars == <<named, data, cref, decomm, inc, phase, lst, llog, told,
          head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
          passes, crashes, losses, migrations, transferred>>

On(r) == r \in Rules

TypeOK ==
    /\ named \in BOOLEAN /\ data \in BOOLEAN /\ cref \in BOOLEAN
    /\ transferred \in BOOLEAN
    /\ phase \in {"serving", "down"}
    /\ lst \in LocalStates
    /\ head \in HeadStates
    /\ xfer \in XferStates
    /\ gphase \in {"idle", "read", "listed"}

Init ==
    \* Start right after a storage v11 ephemeral fork succeeded on host incarnation 1.
    /\ named = TRUE /\ data = TRUE /\ cref = TRUE
    /\ decomm = {}
    /\ inc = 1
    /\ phase = "serving"
    /\ lst = "ephemeral"
    /\ llog = 0 /\ told = 0
    /\ head = "ephemeral" /\ head_inc = 1 /\ xfer = "none" /\ xfer_inc = 0 /\ hlog = 0
    /\ gphase = "idle" /\ gnamed = TRUE /\ grefs = FALSE
    /\ passes = 0 /\ crashes = 0 /\ losses = 0 /\ migrations = 0 /\ transferred = FALSE

\* ---- Parent version drop and GC ----

Drop ==
    /\ named
    /\ named' = FALSE
    /\ UNCHANGED <<data, cref, decomm, inc, phase, lst, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

GcRead ==
    /\ gphase = "idle" /\ passes < MaxPasses /\ data
    /\ gphase' = "read" /\ gnamed' = named /\ passes' = passes + 1
    /\ UNCHANGED <<named, data, cref, decomm, inc, phase, lst, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, grefs,
                   crashes, losses, migrations, transferred>>

GcList ==
    /\ gphase = "read"
    /\ gphase' = "listed"
    /\ grefs' = cref
    /\ UNCHANGED <<named, data, cref, decomm, inc, phase, lst, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gnamed,
                   passes, crashes, losses, migrations, transferred>>

GcDelete ==
    /\ gphase = "listed"
    /\ data' = (data /\ (gnamed \/ grefs))
    /\ gphase' = "idle"
    /\ UNCHANGED <<named, cref, decomm, inc, phase, lst, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

\* ---- Guest commits while ephemeral ----

Commit ==
    /\ phase = "serving" /\ lst = "ephemeral" /\ xfer = "none" /\ llog < MaxCommits
    /\ llog' = llog + 1
    /\ told' = told + 1
    /\ UNCHANGED <<named, data, cref, decomm, inc, phase, lst,
                   head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

\* ---- Promotion steps (storage v11: 1 CAS on `<child>head`, permanent `cref`) ----

\* Step 1: 1-CAS transition `ephemeral_owner: Some(inc)` -> `ephemeral_owner: None, promoting: Some(inc)`.
PromoteStage ==
    /\ phase = "serving" /\ lst \in {"ephemeral", "committing"}
    /\ inc \notin decomm
    /\ head = "ephemeral" /\ head_inc = inc
    /\ On("refusePromoteDuringTransfer") => (xfer = "none")
    /\ head' = "promoting"
    /\ UNCHANGED <<named, data, cref, decomm, inc, phase, lst, llog, told,
                   head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

\* Step 2: durably mark `PROMOTING_MARKER` on disk before swapping `<child>head` to `uploaded`.
PromoteMark ==
    /\ phase = "serving" /\ lst = "ephemeral" /\ head = "promoting" /\ head_inc = inc
    /\ On("refusePromoteDuringTransfer") => (xfer = "none")
    /\ lst' = "committing"
    /\ UNCHANGED <<named, data, cref, decomm, inc, phase, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

\* Step 3: upload delta extents & checkpoint and swap `<child>head` atomically (clearing `promoting`).
PromoteUpload ==
    /\ phase = "serving"
    /\ head = "promoting" /\ head_inc = inc
    /\ On("refusePromoteDuringTransfer") => (xfer = "none")
    /\ IF On("markerBeforeUpload")
       THEN lst = "committing"
       ELSE lst \in {"ephemeral", "committing"}
    /\ head' = "uploaded"
    /\ head_inc' = 0
    /\ hlog' = llog
    /\ lst' = "uploaded"
    /\ UNCHANGED <<named, data, cref, decomm, inc, phase, llog, told,
                   xfer, xfer_inc, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

\* Step 4: flip local cell directory from ephemeral to bucket-backed (or finish after a crash
\* where `<child>head` is already uploaded, i.e. `Promoted::AlreadyUploaded`).
PromoteFlip ==
    /\ phase = "serving"
    /\ IF On("uploadBeforeFlip")
       THEN lst = "uploaded" \/ (lst \in {"ephemeral", "committing"} /\ head = "uploaded")
       ELSE lst \in {"ephemeral", "committing", "uploaded"}
    /\ lst' = "bucket"
    /\ UNCHANGED <<named, data, cref, decomm, inc, phase, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

\* ---- Crashes, restarts, disk loss, live handover, decommission, collector abandon ----

Crash ==
    /\ phase = "serving" /\ crashes < MaxCrashes
    /\ crashes' = crashes + 1
    /\ phase' = "down"
    /\ lst' = IF lst \in {"bucket", "lost", "committing"} THEN lst
              ELSE IF lst = "uploaded" /\ On("markerBeforeUpload") THEN "committing"
              ELSE "ephemeral"
    /\ UNCHANGED <<named, data, cref, decomm, inc, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, losses, migrations, transferred>>

Start ==
    /\ phase = "down"
    /\ ~(inc \in decomm /\ lst \in {"ephemeral", "committing"})
    /\ phase' = "serving"
    /\ UNCHANGED <<named, data, cref, decomm, inc, lst, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

LoseDisk ==
    /\ losses < MaxLosses
    /\ losses' = losses + 1
    /\ inc' = inc + 1
    /\ phase' = "down"
    /\ lst' = "lost"
    /\ UNCHANGED <<named, data, cref, decomm, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, migrations, transferred>>

\* Prepare live handover of an ephemeral or staged-promoting cell via `Transfer::Pending`.
MigratePrepare ==
    /\ phase = "serving" /\ migrations < 1
    /\ lst = "ephemeral" /\ head \in {"ephemeral", "promoting"}
    /\ xfer = "none" /\ inc \notin decomm
    /\ xfer' = "pending"
    /\ xfer_inc' = inc + 1
    /\ UNCHANGED <<named, data, cref, decomm, inc, phase, lst, llog, told,
                   head, head_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

\* Target accepts live handover via single CAS, moving `head_inc` (`ephemeral_owner` or `promoting`)
\* to `xfer_inc`.
MigrateAccept ==
    /\ phase = "serving" /\ xfer = "pending"
    /\ migrations' = migrations + 1
    /\ inc' = xfer_inc
    /\ head_inc' = IF head \in {"ephemeral", "promoting"} /\ On("transferHeadOnMigrate")
                   THEN xfer_inc ELSE head_inc
    /\ xfer' = "none"
    /\ xfer_inc' = 0
    /\ transferred' = (transferred \/ (head = "promoting" /\ head_inc' = xfer_inc))
    /\ lst' = "ephemeral"
    /\ UNCHANGED <<named, data, cref, decomm, phase, llog, told,
                   head, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses>>

DecommissionWriteTombstone ==
    /\ \E k \in 1..inc :
        /\ k \notin decomm
        /\ k < inc
        /\ decomm' = decomm \cup {k}
    /\ UNCHANGED <<named, data, cref, inc, phase, lst, llog, told,
                   head, head_inc, xfer, xfer_inc, hlog, gphase, gnamed, grefs,
                   passes, crashes, losses, migrations, transferred>>

\* `collector::abandon` checks `<child>head` alone (no `<parent>/refs/<at>/` listing):
\* abandons an `"ephemeral"` or `"promoting"` head once its owner incarnation (and pending transfer
\* target, if any) is decommissioned, then retires `cref`.
ChildGcAbandon ==
    /\ head \in {"ephemeral", "promoting"}
    /\ IF On("incarnationMatch") THEN head_inc \in decomm ELSE decomm # {}
    /\ (xfer = "pending") => (xfer_inc \in decomm)
    /\ head' = "deleted"
    /\ head_inc' = 0
    /\ xfer' = "none"
    /\ xfer_inc' = 0
    /\ cref' = FALSE
    /\ UNCHANGED <<named, data, decomm, inc, phase, lst, llog, told,
                   hlog, gphase, gnamed, grefs, passes, crashes, losses,
                   migrations, transferred>>

Next ==
    \/ Drop \/ GcRead \/ GcList \/ GcDelete
    \/ Commit
    \/ PromoteStage \/ PromoteMark \/ PromoteUpload \/ PromoteFlip
    \/ Crash \/ Start \/ LoseDisk \/ MigratePrepare \/ MigrateAccept
    \/ DecommissionWriteTombstone \/ ChildGcAbandon

Spec == Init /\ [][Next]_vars

\* ---- Invariants ----

NothingNeededGone ==
    /\ (lst \in {"ephemeral", "committing", "uploaded"} /\ inc \notin decomm) => data
    /\ (lst = "bucket" \/ head = "uploaded") => data

PromotedLosesNothing ==
    (lst = "bucket") => (head = "uploaded" /\ hlog >= told)

LivePromotionNotDeleted ==
    (lst \in {"ephemeral", "committing"} /\ inc \notin decomm) => head # "deleted"

\* ---- Reachability witnesses (negated in Reaches*.cfg) ----

NoPromotedAfterDrop == ~(lst = "bucket" /\ ~named /\ cref /\ data)
NoTransferredReadyAfterDecomm ==
    ~(transferred /\ head = "promoting" /\ head_inc = 2 /\ 1 \in decomm /\ lst = "ephemeral")
NoDeadStagedAbandon ==
    ~(lst = "lost" /\ head = "deleted" /\ ~cref)
=============================================================================
