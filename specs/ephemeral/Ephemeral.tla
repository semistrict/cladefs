---------------------------- MODULE Ephemeral ----------------------------
(***************************************************************************)
(* Copyright 2026 The cladefs Authors. All rights reserved.                  *)
(* Use of this source code is governed by a BSD-style license that can be *)
(* found in the LICENSE file.                                              *)
(*                                                                         *)
(* Storage v11 / bucket layout 43 ephemeral cells:                         *)
(* Every ephemeral cell has a `<child>head` record in the bucket carrying  *)
(* `ephemeral_owner: Some(inc)` and ONE permanent `<parent>refs/<at>/<c>`  *)
(* reference written at fork and retired only after `<child>head` is       *)
(* deleted. Live migration uses the unified `layout::Transfer` CAS on      *)
(* `<child>head` (no per-incarnation refs, no local host journal, no       *)
(* `accepted/` table, no `MigrateRelease`, no `list_origin_single_page`).  *)
(*                                                                         *)
(* Rules (each has a failing `No*.cfg` mutation and `Reaches*.cfg` witness *)
(* under `specs/ephemeral/mutations/`):                                    *)
(* - forksReferFirst: write permanent `<parent>refs/<at>/<c>` before       *)
(*   verifying parent head still names the version (NoForksReferFirst).    *)
(* - sourceGivesUpFirst: source stops committing before publishing         *)
(*   `Transfer::Pending` on `<child>head` (NoSourceGivesUpFirst).          *)
(* - openAtNamed: target verifies staged digest (`log >= xferLog`) before  *)
(*   committing `Decision::Accept` (NoOpenAtNamed).                        *)
(* - casCommit: target serves only after winning the `<child>head`         *)
(*   `Transfer` CAS against any concurrent abort (NoCasCommit).            *)
(* - abandonChecksBothPending: `collector::abandon` refuses to abandon a   *)
(*   `Transfer::Pending` head unless BOTH `owner` and `target` are         *)
(*   decommissioned (NoAbandonChecksBothPending).                          *)
(* - abandonConditionalCas: `collector::abandon` CASes `<child>head` to    *)
(*   `deleted` at its pre-check version so concurrent handovers to a live  *)
(*   target cannot be clobbered (NoAbandonConditionalCas).                 *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Hosts,          \* the hosts
    Cells,          \* the ephemeral cells, each forked at most once
    NoHost,         \* sentinel host
    MaxCommits,     \* max commits on a cell
    MaxMigrations,  \* max handover preparations across the run
    MaxCrashes,     \* max daemon crashes (keeping disk)
    MaxLosses,      \* max disk losses (new incarnation)
    MaxPasses,      \* max collector passes (parent + child abandon)
    Rules           \* rules in force (AllRules except in mutations)

AllRules == {
    "forksReferFirst",
    "sourceGivesUpFirst",
    "openAtNamed",
    "casCommit",
    "abandonChecksBothPending",
    "abandonConditionalCas"
}

ASSUME Rules \subseteq AllRules
ASSUME NoHost \notin Hosts
ASSUME Cells # {}

HostStates == {"none", "forking", "early", "failing", "writer", "handing", "staged", "committed"}
HeadStates == {"none", "forking", "live", "deleted"}
XferStates == {"none", "pending"}

NoInc == <<NoHost, 0>>

VARIABLES
    named,              \* parent head still names the forked version
    data,               \* parent version data is whole in the bucket
    cref,               \* permanent `<parent>refs/<at>/<c>` exists in bucket
    head,               \* `<child>head` state
    owner,              \* `<child>head.ephemeral_owner` incarnation
    xfer,               \* `<child>head.transfer` state ("none" | "pending")
    xferTarget,         \* `<child>head.transfer.target_incarnation`
    xferLog,            \* committed log sealed when publishing `Transfer::Pending`
    headVer,            \* monotonic object version of `<child>head` for CAS
    decomm,             \* set of decommissioned <<host, inc>> tombstones
    inc,                \* each host's current incarnation number
    phase,              \* each host's daemon phase: "serving" | "down"
    st,                 \* per-host, per-cell local state
    stagedVer,          \* `headVer[c]` bound to `.handover-<group>-<c>` when staged (0 otherwise)
    log,                \* per-host, per-cell local committed log length
    told,               \* highest commit acknowledged Local to guest per cell
    forked,             \* whether fork has started for each cell
    gphase,             \* parent collector pass: "idle" | "read" | "listed"
    gnamed,             \* parent head snapshot in parent collector pass
    grefs,              \* whether any permanent ref existed in parent collector pass
    aphase,             \* child abandon pass: "idle" | "read"
    acell,              \* cell inspected by child abandon pass
    aver,               \* pre-check `<child>head` version read by abandon pass
    aowner,             \* `ephemeral_owner` read by abandon pass
    atarget,            \* `transfer.target_incarnation` read by abandon pass
    axfer,              \* `transfer` state read by abandon pass
    passes, crashes, losses, migrations,
    handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned

vars == <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
          inc, phase, st, stagedVer, log, told, forked,
          gphase, gnamed, grefs,
          aphase, acell, aver, aowner, atarget, axfer,
          passes, crashes, losses, migrations,
          handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

On(r) == r \in Rules
I(h) == <<h, inc[h]>>
Serving(h, c) == st[h][c] = "writer" \/ (st[h][c] = "handing" /\ ~On("sourceGivesUpFirst"))
Max(a, b) == IF a > b THEN a ELSE b

TypeOK ==
    /\ named \in BOOLEAN /\ data \in BOOLEAN
    /\ cref \in [Cells -> BOOLEAN]
    /\ head \in [Cells -> HeadStates]
    /\ xfer \in [Cells -> XferStates]
    /\ phase \in [Hosts -> {"serving", "down"}]
    /\ st \in [Hosts -> [Cells -> HostStates]]
    /\ gphase \in {"idle", "read", "listed"}
    /\ aphase \in {"idle", "read"}

Init ==
    /\ named = TRUE /\ data = TRUE
    /\ cref = [c \in Cells |-> FALSE]
    /\ head = [c \in Cells |-> "none"]
    /\ owner = [c \in Cells |-> NoInc]
    /\ xfer = [c \in Cells |-> "none"]
    /\ xferTarget = [c \in Cells |-> NoInc]
    /\ xferLog = [c \in Cells |-> 0]
    /\ headVer = [c \in Cells |-> 0]
    /\ decomm = {}
    /\ inc = [h \in Hosts |-> 0]
    /\ phase = [h \in Hosts |-> "serving"]
    /\ st = [h \in Hosts |-> [c \in Cells |-> "none"]]
    /\ stagedVer = [h \in Hosts |-> [c \in Cells |-> 0]]
    /\ log = [h \in Hosts |-> [c \in Cells |-> 0]]
    /\ told = [c \in Cells |-> 0]
    /\ forked = [c \in Cells |-> FALSE]
    /\ gphase = "idle" /\ gnamed = TRUE /\ grefs = FALSE
    /\ aphase = "idle" /\ acell = (CHOOSE c \in Cells : TRUE)
    /\ aver = 0 /\ aowner = NoInc /\ atarget = NoInc /\ axfer = "none"
    /\ passes = 0 /\ crashes = 0 /\ losses = 0 /\ migrations = 0
    /\ handovers = 0 /\ aborts = 0 /\ bootRecovered = 0
    /\ abandoned = 0 /\ bothDeadAbandoned = 0

\* ---- Parent version drop and parent collector ----

Drop ==
    /\ named
    /\ named' = FALSE
    /\ UNCHANGED <<data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, st, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

GcRead ==
    /\ gphase = "idle" /\ passes < MaxPasses /\ data
    /\ gphase' = "read" /\ gnamed' = named /\ passes' = passes + 1
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, st, stagedVer, log, told, forked,
                   grefs, aphase, acell, aver, aowner, atarget, axfer,
                   crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

GcList ==
    /\ gphase = "read"
    /\ gphase' = "listed"
    /\ grefs' = (\E c \in Cells : cref[c])
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, st, stagedVer, log, told, forked,
                   gnamed, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

GcDelete ==
    /\ gphase = "listed"
    /\ data' = (data /\ (gnamed \/ grefs))
    /\ gphase' = "idle"
    /\ UNCHANGED <<named, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, st, stagedVer, log, told, forked,
                   gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* ---- Ephemeral fork (v11: Forking head -> permanent cref -> verify parent -> live head) ----

ForkBegin(h, c) ==
    /\ phase[h] = "serving" /\ ~forked[c] /\ I(h) \notin decomm
    /\ forked' = [forked EXCEPT ![c] = TRUE]
    /\ IF On("forksReferFirst")
       THEN /\ head' = [head EXCEPT ![c] = "forking"]
            /\ owner' = [owner EXCEPT ![c] = I(h)]
            /\ headVer' = [headVer EXCEPT ![c] = @ + 1]
            /\ cref' = [cref EXCEPT ![c] = TRUE]
            /\ st' = [st EXCEPT ![h][c] = "forking"]
       ELSE /\ named
            /\ head' = head /\ owner' = owner /\ headVer' = headVer /\ cref' = cref
            /\ st' = [st EXCEPT ![h][c] = "early"]
    /\ UNCHANGED <<named, data, xfer, xferTarget, xferLog, decomm,
                   inc, phase, stagedVer, log, told,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

ForkRead(h, c) ==
    /\ phase[h] = "serving" /\ st[h][c] = "forking" /\ head[c] = "forking" /\ owner[c] = I(h)
    /\ IF named /\ I(h) \notin decomm
       THEN /\ head' = [head EXCEPT ![c] = "live"]
            /\ owner' = owner
            /\ headVer' = [headVer EXCEPT ![c] = @ + 1]
            /\ st' = [st EXCEPT ![h][c] = "writer"]
       ELSE /\ head' = [head EXCEPT ![c] = "deleted"]
            /\ owner' = [owner EXCEPT ![c] = NoInc]
            /\ headVer' = [headVer EXCEPT ![c] = @ + 1]
            /\ st' = [st EXCEPT ![h][c] = "failing"]
    /\ UNCHANGED <<named, data, cref, xfer, xferTarget, xferLog, decomm,
                   inc, phase, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

ForkLate(h, c) ==
    /\ phase[h] = "serving" /\ st[h][c] = "early"
    /\ cref' = [cref EXCEPT ![c] = TRUE]
    /\ head' = [head EXCEPT ![c] = "live"]
    /\ owner' = [owner EXCEPT ![c] = I(h)]
    /\ headVer' = [headVer EXCEPT ![c] = @ + 1]
    /\ st' = [st EXCEPT ![h][c] = "writer"]
    /\ UNCHANGED <<named, data, xfer, xferTarget, xferLog, decomm,
                   inc, phase, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

ForkFail(h, c) ==
    /\ phase[h] = "serving" /\ st[h][c] = "failing"
    /\ cref' = [cref EXCEPT ![c] = FALSE]
    /\ st' = [st EXCEPT ![h][c] = "none"]
    /\ UNCHANGED <<named, data, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* ---- Guest commits ----

Commit(h, c) ==
    /\ phase[h] = "serving" /\ Serving(h, c) /\ log[h][c] < MaxCommits
    /\ log' = [log EXCEPT ![h][c] = @ + 1]
    /\ told' = [told EXCEPT ![c] = Max(@, log[h][c] + 1)]
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, st, stagedVer, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* ---- Live handover via `<child>head` + `layout::Transfer` CAS ----

\* Source quiesces cell and CASes `<child>head` to set `Transfer::Pending` naming `I(t)`.
TransferPrepare(s, t, c) ==
    /\ s # t /\ phase[s] = "serving" /\ st[s][c] = "writer"
    /\ head[c] = "live" /\ owner[c] = I(s) /\ xfer[c] = "none"
    /\ migrations < MaxMigrations
    /\ migrations' = migrations + 1
    /\ xfer' = [xfer EXCEPT ![c] = "pending"]
    /\ xferTarget' = [xferTarget EXCEPT ![c] = I(t)]
    /\ xferLog' = [xferLog EXCEPT ![c] = log[s][c]]
    /\ headVer' = [headVer EXCEPT ![c] = @ + 1]
    /\ st' = [st EXCEPT ![s][c] = "handing"]
    /\ UNCHANGED <<named, data, cref, head, owner, decomm,
                   inc, phase, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Target stages files from source into `.handover-<group>-<c>` (full copy, or stale partial
\* pre-copy when `~On("openAtNamed")` allows skipping final digest verification).
TargetStage(t, c) ==
    /\ phase[t] = "serving" /\ st[t][c] = "none"
    /\ head[c] = "live" /\ xfer[c] = "pending" /\ xferTarget[c] = I(t)
    /\ \E l \in (IF On("openAtNamed") THEN {xferLog[c]} ELSE 0..xferLog[c]) :
        /\ log' = [log EXCEPT ![t][c] = l]
        /\ st' = [st EXCEPT ![t][c] = "staged"]
        /\ stagedVer' = [stagedVer EXCEPT ![t][c] = headVer[c]]
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Target commits handover with a single bucket CAS (`resolve_single(Decision::Accept)`), moving
\* `ephemeral_owner` to `I(t)` and clearing `transfer = None`. Rename happens next (`TargetInstall`),
\* so a crash here tests boot recovery of `.handover-*`.
TargetAccept(t, c) ==
    /\ phase[t] = "serving" /\ st[t][c] = "staged"
    /\ IF On("casCommit")
       THEN /\ head[c] = "live" /\ xfer[c] = "pending" /\ xferTarget[c] = I(t)
            /\ stagedVer[t][c] = headVer[c]
            /\ owner' = [owner EXCEPT ![c] = I(t)]
            /\ xfer' = [xfer EXCEPT ![c] = "none"]
            /\ xferTarget' = [xferTarget EXCEPT ![c] = NoInc]
            /\ xferLog' = [xferLog EXCEPT ![c] = 0]
            /\ headVer' = [headVer EXCEPT ![c] = @ + 1]
       ELSE UNCHANGED <<owner, xfer, xferTarget, xferLog, headVer>>
    /\ st' = [st EXCEPT ![t][c] = "committed"]
    /\ stagedVer' = [stagedVer EXCEPT ![t][c] = 0]
    /\ handovers' = handovers + 1
    /\ UNCHANGED <<named, data, cref, head, decomm,
                   inc, phase, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Target renames `.handover-*` into place and begins serving.
TargetInstall(t, c) ==
    /\ phase[t] = "serving" /\ st[t][c] = "committed"
    /\ st' = [st EXCEPT ![t][c] = "writer"]
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Target drops an uncommitted `.handover-*` staging directory when its transfer is no longer pending.
TargetDropStaged(t, c) ==
    /\ phase[t] = "serving" /\ st[t][c] = "staged"
    /\ ~(head[c] = "live" /\ xfer[c] = "pending" /\ xferTarget[c] = I(t) /\ stagedVer[t][c] = headVer[c])
    /\ st' = [st EXCEPT ![t][c] = "none"]
    /\ stagedVer' = [stagedVer EXCEPT ![t][c] = 0]
    /\ log' = [log EXCEPT ![t][c] = 0]
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Source deletes its local directory once `<child>head` belongs to the target (normal completion or
\* after discovering target won the CAS on abort).
SourceClean(s, c) ==
    /\ phase[s] = "serving" /\ st[s][c] = "handing"
    /\ head[c] = "live" /\ owner[c] # I(s) /\ xfer[c] = "none"
    /\ st' = [st EXCEPT ![s][c] = "none"]
    /\ log' = [log EXCEPT ![s][c] = 0]
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, stagedVer, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Source aborts a pending handover via single bucket CAS (`resolve_single(Decision::Abort)`),
\* clearing `transfer = None` and resuming serving on source.
SourceAbort(s, c) ==
    /\ phase[s] = "serving" /\ st[s][c] = "handing"
    /\ head[c] = "live" /\ owner[c] = I(s) /\ xfer[c] = "pending"
    /\ xfer' = [xfer EXCEPT ![c] = "none"]
    /\ xferTarget' = [xferTarget EXCEPT ![c] = NoInc]
    /\ xferLog' = [xferLog EXCEPT ![c] = 0]
    /\ headVer' = [headVer EXCEPT ![c] = @ + 1]
    /\ st' = [st EXCEPT ![s][c] = "writer"]
    /\ aborts' = aborts + 1
    /\ UNCHANGED <<named, data, cref, head, owner, decomm,
                   inc, phase, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, bootRecovered, abandoned, bothDeadAbandoned>>

\* ---- Crashes, restarts (with `.handover-*` boot recovery), disk loss, decommission ----

Crash(h) ==
    /\ phase[h] = "serving" /\ crashes < MaxCrashes
    /\ crashes' = crashes + 1
    /\ phase' = [phase EXCEPT ![h] = "down"]
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, st, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Daemon boots: refuses to serve if decommissioned, completes any committed `.handover-*` rename,
\* and drops uncommitted `.handover-*` staging.
Start(h) ==
    /\ phase[h] = "down"
    /\ I(h) \notin decomm
    /\ phase' = [phase EXCEPT ![h] = "serving"]
    /\ st' = [st EXCEPT ![h] = [c \in Cells |->
                IF st[h][c] = "committed" /\ head[c] = "live" /\ owner[c] = I(h) THEN "writer"
                ELSE IF st[h][c] = "staged" /\ ~(head[c] = "live" /\ owner[c] = I(h)) THEN "none"
                ELSE st[h][c]]]
    /\ stagedVer' = [stagedVer EXCEPT ![h] = [c \in Cells |->
                IF st[h][c] = "staged" /\ ~(head[c] = "live" /\ owner[c] = I(h)) THEN 0
                ELSE stagedVer[h][c]]]
    /\ log' = [log EXCEPT ![h] = [c \in Cells |->
                IF st[h][c] = "staged" /\ ~(head[c] = "live" /\ owner[c] = I(h)) THEN 0
                ELSE log[h][c]]]
    /\ bootRecovered' = bootRecovered +
        Cardinality({c \in Cells : st[h][c] = "committed" /\ head[c] = "live" /\ owner[c] = I(h)})
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, abandoned, bothDeadAbandoned>>

\* Disk lost: local files vanish and the host returns in a new incarnation.
Lose(h) ==
    /\ losses < MaxLosses
    /\ losses' = losses + 1
    /\ inc' = [inc EXCEPT ![h] = @ + 1]
    /\ phase' = [phase EXCEPT ![h] = "down"]
    /\ st' = [st EXCEPT ![h] = [c \in Cells |-> "none"]]
    /\ stagedVer' = [stagedVer EXCEPT ![h] = [c \in Cells |-> 0]]
    /\ log' = [log EXCEPT ![h] = [c \in Cells |-> 0]]
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Operator decommissions an incarnation no host holds any more: writes tombstone.
Decommission(h, k) ==
    /\ k < inc[h]
    /\ <<h, k>> \notin decomm
    /\ decomm' = decomm \cup {<<h, k>>}
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer,
                   inc, phase, st, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* ---- Collector abandonment of dead ephemeral heads (`collector::abandon`) ----

AbandonRead(c) ==
    /\ aphase = "idle" /\ passes < MaxPasses /\ head[c] = "live"
    /\ aphase' = "read"
    /\ acell' = c
    /\ aver' = headVer[c]
    /\ aowner' = owner[c]
    /\ atarget' = xferTarget[c]
    /\ axfer' = xfer[c]
    /\ passes' = passes + 1
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, st, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

AbandonCommit ==
    /\ aphase = "read"
    /\ aowner \in decomm
    /\ (axfer = "pending" /\ On("abandonChecksBothPending")) => (atarget \in decomm)
    /\ aphase' = "idle"
    /\ IF On("abandonConditionalCas") /\ headVer[acell] # aver
       THEN UNCHANGED <<head, owner, xfer, xferLog, headVer, abandoned, bothDeadAbandoned>>
       ELSE /\ head' = [head EXCEPT ![acell] = "deleted"]
            /\ owner' = [owner EXCEPT ![acell] = NoInc]
            /\ xfer' = [xfer EXCEPT ![acell] = "none"]
            /\ xferLog' = [xferLog EXCEPT ![acell] = 0]
            /\ headVer' = [headVer EXCEPT ![acell] = @ + 1]
            /\ abandoned' = abandoned + 1
            /\ bothDeadAbandoned' = bothDeadAbandoned + (IF axfer = "pending" THEN 1 ELSE 0)
    \* Leave `xferTarget` untouched on delete so `LiveCellNotAbandoned` catches abandoning a live
    \* pending target when `~On("abandonChecksBothPending")`.
    /\ UNCHANGED <<named, data, cref, xferTarget, decomm,
                   inc, phase, st, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered>>

AbandonDismiss ==
    /\ aphase = "read"
    /\ aphase' = "idle"
    /\ UNCHANGED <<named, data, cref, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, st, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

\* Once `<child>head` is deleted, collector retires the permanent `<parent>refs/<at>/<c>`.
GcRetireRef(c) ==
    /\ head[c] = "deleted" /\ cref[c]
    /\ cref' = [cref EXCEPT ![c] = FALSE]
    /\ UNCHANGED <<named, data, head, owner, xfer, xferTarget, xferLog, headVer, decomm,
                   inc, phase, st, stagedVer, log, told, forked,
                   gphase, gnamed, grefs, aphase, acell, aver, aowner, atarget, axfer,
                   passes, crashes, losses, migrations,
                   handovers, aborts, bootRecovered, abandoned, bothDeadAbandoned>>

Next ==
    \/ Drop \/ GcRead \/ GcList \/ GcDelete
    \/ \E c \in Cells : AbandonRead(c) \/ GcRetireRef(c)
    \/ AbandonCommit \/ AbandonDismiss
    \/ \E h \in Hosts, c \in Cells :
        \/ ForkBegin(h, c) \/ ForkRead(h, c) \/ ForkLate(h, c) \/ ForkFail(h, c)
        \/ Commit(h, c)
        \/ \E t \in Hosts : TransferPrepare(h, t, c)
        \/ TargetStage(h, c) \/ TargetAccept(h, c) \/ TargetInstall(h, c) \/ TargetDropStaged(h, c)
        \/ SourceClean(h, c) \/ SourceAbort(h, c)
    \/ \E h \in Hosts : Crash(h) \/ Start(h) \/ Lose(h)
    \/ \E h \in Hosts, k \in 0..MaxLosses : Decommission(h, k)

Spec == Init /\ [][Next]_vars

HostPerms == Permutations(Hosts)

\* ---- Invariants ----

\* Every live non-decommissioned host serving or holding a committed cell sees parent data whole.
NothingNeededGone ==
    \A h \in Hosts, c \in Cells :
        (I(h) \notin decomm
         /\ (st[h][c] \in {"writer", "committed"}
             \/ (st[h][c] = "handing" /\ owner[c] = I(h)))) => data

\* At most one host serves a cell's guest.
OneWriter ==
    \A c \in Cells : Cardinality({h \in Hosts : Serving(h, c)}) <= 1

\* Every serving or committed host holds every commit acknowledged Local to the guest.
HandOverLosesNothing ==
    \A h \in Hosts, c \in Cells :
        st[h][c] \in {"writer", "committed"} => log[h][c] >= told[c]

\* Collector never abandons a live non-decommissioned owner or a live pending handover target.
LiveCellNotAbandoned ==
    \A h \in Hosts, c \in Cells :
        (/\ I(h) \notin decomm
         /\ (st[h][c] \in {"writer", "committed"}
             \/ (st[h][c] = "handing" /\ owner[c] = I(h))
             \/ (st[h][c] = "staged" /\ log[h][c] >= told[c] /\ xferTarget[c] = I(h))))
        => head[c] # "deleted"

\* ---- Reachability witnesses (negated in Reaches*.cfg) ----

NoHandOver == handovers = 0
NoHandOverBack == handovers < 2
NoAbortResume == aborts = 0
NoBootRecovery == bootRecovered = 0
NoCollected == ~(abandoned > 0 /\ ~data)
NoBothDeadPendingAbandon == bothDeadAbandoned = 0
=============================================================================
