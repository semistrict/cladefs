------------------------- MODULE EphemeralKeeper -------------------------
(***************************************************************************)
(* Copyright 2026 The cladefs Authors. All rights reserved.                  *)
(* Use of this source code is governed by a BSD-style license that can be  *)
(* found in the LICENSE file.                                              *)
(*                                                                         *)
(* Set-valued per-child ephemeral keeper protocol (bucket layout v42,      *)
(* `refs/<at>/ephemeral/<CHILD_TENANT>.<CHILD_ID>`):                       *)
(*                                                                         *)
(* Each rule below has a reachability witness (`Reaches*.cfg`) and a       *)
(* failing mutation (`No*.cfg`) under `specs/ephemeral-keeper/mutations/`: *)
(*                                                                         *)
(* - soleOwnerFastDelete: an owner that created the keeper and never       *)
(*   began a migration (`~migrated`) may retire it with a plain DELETE     *)
(*   (0 GETs, 0 PUTs); once migration begins (`migrated`), plain DELETE is *)
(*   forbidden or it can erase a joined target incarnation.                *)
(* - casRetiredBeforeDelete: conditional retirement removes dead           *)
(*   incarnations via CAS (`PutMode::Update`), issuing unconditional       *)
(*   DELETE only after the keeper has transitioned to `{}` (terminal       *)
(*   Retired, which refuses all future joins). Without CAS-to-`{}` first,  *)
(*   a concurrent join between read and unconditional DELETE is lost.      *)
(* - abandonConditionalHead: `collector::abandon` reads `(head, head_ver)` *)
(*   before reading `keeper`, and its final write marking `head` deleted   *)
(*   is conditional on `head_ver` unchanged. Without it, a promotion       *)
(*   completing and retiring `keeper` between the two reads gets           *)
(*   wrongfully marked deleted.                                            *)
(* - lateKeeperBackstop: a delayed `Create({1})` landing after             *)
(*   `decommission(1)` already deleted its index entry is retired by the   *)
(*   parent collector's dropped-origin body read, letting parent data be   *)
(*   reclaimed.                                                            *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Rules

AllRules == {
    "soleOwnerFastDelete",
    "casRetiredBeforeDelete",
    "abandonConditionalHead",
    "lateKeeperBackstop"
}

ASSUME Rules \subseteq AllRules

Incs == {1, 2}
NoneKeeper == {0}
KeeperVals == {NoneKeeper} \cup SUBSET Incs
NoRetireRead == <<0, 0, FALSE>>
NoAbandon == <<0, 0>>
HeadStates == {"none", "ready", "uploaded", "deleted"}

VARIABLES
    keeper,         \* NoneKeeper ({0}) or subset of Incs; {} is terminal Retired (swaps >= 1)
    kver,           \* monotonic ETag/version of keeper (0 when never written)
    index,          \* subset of Incs having an ephemeral/<B>/<INC>/... index entry
    decomm,         \* subset of Incs with a .decommissioned tombstone
    live,           \* subset of Incs currently serving the ephemeral fork on disk
    migrated,       \* TRUE once host 1 durably bumped epoch >= 1 before MigratePrepare
    late_put,       \* TRUE if an in-flight Create({1}) has not yet landed
    named,          \* TRUE if parent head still names the forked version
    data,           \* TRUE if parent version data is intact in the bucket
    head,           \* child's bucket head state
    head_inc,       \* child's head.promoting incarnation (0 if None)
    head_ver,       \* monotonic version of child's head object
    cref,           \* TRUE if promotion wrote child's durable clone reference
    retire_read,    \* NoRetireRead or <<inc, kver_seen, saw_sole>> for in-flight conditional retire
    abandon_read,   \* NoAbandon or <<head_inc_seen, head_ver_seen>> read before GET keeper
    abandon_chk,    \* NoAbandon or <<head_inc_seen, head_ver_seen>> after GET keeper saw gone
    \* Reachability witnesses (do not affect transitions)
    fast_deleted,
    cas_retired,
    crashed_retired,
    abandon_raced,
    late_landed

vars == <<keeper, kver, index, decomm, live, migrated, late_put, named, data,
          head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
          fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

On(r) == r \in Rules

TypeOK ==
    /\ keeper \in KeeperVals
    /\ kver \in Nat
    /\ index \subseteq Incs
    /\ decomm \subseteq Incs
    /\ live \subseteq Incs
    /\ migrated \in BOOLEAN
    /\ late_put \in BOOLEAN
    /\ named \in BOOLEAN
    /\ data \in BOOLEAN
    /\ head \in HeadStates
    /\ head_inc \in {0, 1, 2}
    /\ head_ver \in Nat
    /\ cref \in BOOLEAN
    /\ fast_deleted \in BOOLEAN
    /\ cas_retired \in BOOLEAN
    /\ crashed_retired \in BOOLEAN
    /\ abandon_raced \in BOOLEAN
    /\ late_landed \in BOOLEAN

\* ---- Initial state: newly forked ephemeral cell on host 1 (v42) ----

Init ==
    /\ keeper = {1}
    /\ kver = 1
    /\ index = {1}
    /\ decomm = {}
    /\ live = {1}
    /\ migrated = FALSE
    /\ late_put = FALSE
    /\ named = FALSE
    /\ data = TRUE
    /\ head = "none"
    /\ head_inc = 0
    /\ head_ver = 0
    /\ cref = FALSE
    /\ retire_read = NoRetireRead
    /\ abandon_read = NoAbandon
    /\ abandon_chk = NoAbandon
    /\ fast_deleted = FALSE
    /\ cas_retired = FALSE
    /\ crashed_retired = FALSE
    /\ abandon_raced = FALSE
    /\ late_landed = FALSE

\* ---- Migration: host 1 bumps epoch >= 1, host 2 joins keeper, handover ----

BeginMigrate ==
    /\ 1 \in live /\ 2 \notin live /\ ~migrated
    /\ 1 \notin decomm
    /\ migrated' = TRUE
    /\ UNCHANGED <<keeper, kver, index, decomm, live, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* Host 2 writes index and CAS-joins `keeper` (refuses terminal `{}` or `NoneKeeper`).
TargetJoin ==
    /\ migrated /\ 2 \notin live /\ 2 \notin decomm
    /\ keeper \notin {NoneKeeper, {}}
    /\ 2 \notin keeper
    /\ index' = index \cup {2}
    /\ keeper' = keeper \cup {2}
    /\ kver' = kver + 1
    /\ live' = live \cup {2}
    /\ UNCHANGED <<decomm, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* Host 1 hands over local serving to host 2 (host 1 now holds a HandedOver entry to retire).
SourceHandOver ==
    /\ migrated /\ 1 \in live /\ 2 \in live
    /\ live' = live \ {1}
    /\ UNCHANGED <<keeper, kver, index, decomm, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* ---- Retirement: sole-owner plain DELETE vs conditional CAS-to-{} then DELETE ----

\* Host 1 deletes its local cell (or finishes HandedOver) and takes the sole-owner plain DELETE
\* fast path (no GET, no conditional PUT). Sound ONLY while `~migrated` (`soleOwnerFastDelete`).
SoleOwnerFastDelete ==
    /\ 1 \in index
    /\ IF On("soleOwnerFastDelete") THEN ~migrated ELSE TRUE
    /\ keeper # NoneKeeper
    /\ live' = live \ {1}
    /\ keeper' = NoneKeeper
    /\ index' = index \ {1}
    /\ fast_deleted' = TRUE
    /\ UNCHANGED <<kver, decomm, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   cas_retired, crashed_retired, abandon_raced, late_landed>>

\* Any host or decommission reaper reads `keeper` to retire an incarnation `i` that is no longer
\* serving (`i \notin live` or `i \in decomm`), recording whether `i` was the sole entry it saw.
RetireRead ==
    /\ retire_read = NoRetireRead
    /\ keeper \notin {NoneKeeper, {}}
    /\ \E i \in keeper :
        /\ (i \notin live \/ i \in decomm)
        /\ retire_read' = <<i, kver, (keeper = {i})>>
    /\ UNCHANGED <<keeper, kver, index, decomm, live, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* Finish conditional retire of `i`:
\* - With `casRetiredBeforeDelete`: CAS `PutMode::Update(kver_seen)` removes `i`, transitioning
\*   to `{}` (terminal Retired) if `i` was the last incarnation (leaving unconditional DELETE to
\*   `DeleteRetiredKeeper`, which also models crashes between `{}` and DELETE).
\* - Without `casRetiredBeforeDelete`: if `retire_read` saw `{i}` alone (`saw_sole`), issue
\*   unconditional DELETE directly without CAS, which races a concurrent `TargetJoin`!
RetireApply ==
    /\ retire_read # NoRetireRead
    /\ LET i == retire_read[1]
           seen_ver == retire_read[2]
           saw_sole == retire_read[3]
       IN
       IF On("casRetiredBeforeDelete") \/ ~saw_sole THEN
           IF keeper \notin {NoneKeeper, {}} /\ kver = seen_ver /\ i \in keeper THEN
               /\ keeper' = keeper \ {i}
               /\ kver' = kver + 1
               /\ index' = index \ {i}
               /\ retire_read' = NoRetireRead
               /\ cas_retired' = (cas_retired \/ (keeper \ {i} = {}))
           ELSE
               \* Precondition mismatch (or already gone/retired): retry cleanly.
               /\ retire_read' = NoRetireRead
               /\ UNCHANGED <<keeper, kver, index, cas_retired>>
       ELSE
           \* Broken mutation: saw `{i}` alone on GET, unconditionally DELETE without CAS-to-`{}`!
           /\ keeper' = NoneKeeper
           /\ index' = index \ {i}
           /\ retire_read' = NoRetireRead
           /\ UNCHANGED <<kver, cas_retired>>
    /\ UNCHANGED <<decomm, live, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, abandon_read, abandon_chk,
                   fast_deleted, crashed_retired, abandon_raced, late_landed>>

\* Unconditional DELETE of a keeper that already reached terminal `{}` (also models cleanup
\* after a crash between CAS-to-`{}` and DELETE).
DeleteRetiredKeeper ==
    /\ keeper = {}
    /\ keeper' = NoneKeeper
    /\ crashed_retired' = TRUE
    /\ UNCHANGED <<kver, index, decomm, live, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, abandon_raced, late_landed>>

\* ---- Promotion & collector::abandon conditional-head race ----

PromoteStage ==
    /\ head = "none"
    /\ \E i \in live :
        /\ i \notin decomm
        /\ head' = "ready"
        /\ head_inc' = i
        /\ head_ver' = head_ver + 1
    /\ UNCHANGED <<keeper, kver, index, decomm, live, migrated, late_put, named, data,
                   cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* Live host completes promotion cutover: writes clone ref, uploads head (`promoting = None`),
\* and retires its ephemeral keeper.
PromoteComplete ==
    /\ head = "ready"
    /\ \E i \in live :
        /\ i \notin decomm
        /\ head' = "uploaded"
        /\ head_inc' = 0
        /\ head_ver' = head_ver + 1
        /\ cref' = TRUE
        /\ live' = {}
        /\ keeper' = NoneKeeper
        /\ index' = {}
    /\ UNCHANGED <<kver, decomm, migrated, late_put, named, data,
                   retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

DecommissionHost ==
    /\ \E i \in Incs :
        /\ i \notin decomm
        /\ (i \in index \/ head_inc = i)
        /\ decomm' = decomm \cup {i}
        \* Decommissioning a host means its local disk is gone (except an in-flight promotion
        \* staged before decommission on another live host).
        /\ live' = IF head = "ready" /\ head_inc = i /\ i \in live /\ 2 \notin live
                   THEN live \* allow testing promotion completing concurrently with abandon
                   ELSE live \ {i}
    /\ UNCHANGED <<keeper, kver, index, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* Step 1 of `collector::abandon`: read staged head + version and observe `head_inc \in decomm`.
AbandonReadHead ==
    /\ abandon_read = NoAbandon /\ abandon_chk = NoAbandon
    /\ head = "ready" /\ head_inc \in decomm
    /\ abandon_read' = <<head_inc, head_ver>>
    /\ UNCHANGED <<keeper, kver, index, decomm, live, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* Step 2 of `collector::abandon`: single atomic GET of `ephemeral/<child>`.
\* Proceeds only if `keeper` is absent or terminally retired `{}` (no live incarnation).
AbandonGetKeeper ==
    /\ abandon_read # NoAbandon /\ abandon_chk = NoAbandon
    /\ IF keeper \in {NoneKeeper, {}} THEN
           /\ abandon_chk' = abandon_read
           /\ abandon_read' = NoAbandon
       ELSE
           \* Live incarnation present in keeper: preserve staged head.
           /\ abandon_read' = NoAbandon
           /\ abandon_chk' = NoAbandon
    /\ UNCHANGED <<keeper, kver, index, decomm, live, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* Step 3 of `collector::abandon`: write deleted head, conditional on `head_ver` unchanged
\* (`abandonConditionalHead`). Without it, overwrites a concurrently promoted head!
AbandonWriteHead ==
    /\ abandon_chk # NoAbandon
    /\ LET seen_ver == abandon_chk[2] IN
       IF On("abandonConditionalHead") THEN
           IF head = "ready" /\ head_ver = seen_ver THEN
               /\ head' = "deleted"
               /\ head_inc' = 0
               /\ head_ver' = head_ver + 1
               /\ abandon_chk' = NoAbandon
               /\ UNCHANGED abandon_raced
           ELSE
               \* Head changed since pre-check read (e.g. promotion completed): fail closed!
               /\ abandon_chk' = NoAbandon
               /\ abandon_raced' = (abandon_raced \/ head = "uploaded")
               /\ UNCHANGED <<head, head_inc, head_ver>>
       ELSE
           \* Broken mutation: unconditionally abandon head even though promotion completed!
           /\ head' = "deleted"
           /\ head_inc' = 0
           /\ head_ver' = head_ver + 1
           /\ abandon_chk' = NoAbandon
           /\ UNCHANGED abandon_raced
    /\ UNCHANGED <<keeper, kver, index, decomm, live, migrated, late_put, named, data,
                   cref, retire_read, abandon_read,
                   fast_deleted, cas_retired, crashed_retired, late_landed>>

\* ---- Board 9968: late keeper Create PUT landing after decommission deleted index ----

LateKeeperInit ==
    /\ keeper = NoneKeeper
    /\ kver = 0
    /\ index = {}
    /\ decomm = {1}
    /\ live = {}
    /\ migrated = FALSE
    /\ late_put = TRUE
    /\ named = FALSE
    /\ data = TRUE
    /\ head = "none"
    /\ head_inc = 0
    /\ head_ver = 0
    /\ cref = FALSE
    /\ retire_read = NoRetireRead
    /\ abandon_read = NoAbandon
    /\ abandon_chk = NoAbandon
    /\ fast_deleted = FALSE
    /\ cas_retired = FALSE
    /\ crashed_retired = FALSE
    /\ abandon_raced = FALSE
    /\ late_landed = FALSE

\* Delayed Create({1}) lands in bucket after decommission already deleted `index`.
LateKeeperLand ==
    /\ late_put /\ keeper = NoneKeeper
    /\ keeper' = {1}
    /\ kver' = kver + 1
    /\ late_put' = FALSE
    /\ late_landed' = TRUE
    /\ UNCHANGED <<index, decomm, live, migrated, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced>>

\* Parent GC Option 2A dropped-origin backstop: on a dropped origin (`~named`) when `decomm # {}`,
\* reads `keeper`'s body and CAS-removes `keeper \cap decomm`, then `DeleteRetiredKeeper` deletes `{}`.
ParentGcBackstop ==
    /\ On("lateKeeperBackstop")
    /\ ~named /\ decomm # {}
    /\ keeper \notin {NoneKeeper, {}}
    /\ (keeper \cap decomm) # {}
    /\ keeper' = keeper \ decomm
    /\ kver' = kver + 1
    /\ UNCHANGED <<index, decomm, live, migrated, late_put, named, data,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

ParentGcReclaim ==
    /\ data /\ ~named /\ keeper = NoneKeeper /\ ~cref /\ ~late_put
    /\ data' = FALSE
    /\ UNCHANGED <<keeper, kver, index, decomm, live, migrated, late_put, named,
                   head, head_inc, head_ver, cref, retire_read, abandon_read, abandon_chk,
                   fast_deleted, cas_retired, crashed_retired, abandon_raced, late_landed>>

\* ---- Specifications ----

Next ==
    \/ BeginMigrate
    \/ TargetJoin
    \/ SourceHandOver
    \/ SoleOwnerFastDelete
    \/ RetireRead
    \/ RetireApply
    \/ DeleteRetiredKeeper
    \/ PromoteStage
    \/ PromoteComplete
    \/ DecommissionHost
    \/ AbandonReadHead
    \/ AbandonGetKeeper
    \/ AbandonWriteHead

Spec == Init /\ [][Next]_vars

LateNext ==
    \/ LateKeeperLand
    \/ ParentGcBackstop
    \/ DeleteRetiredKeeper
    \/ ParentGcReclaim

LateFairSpec ==
    LateKeeperInit
    /\ [][LateNext]_vars
    /\ WF_vars(LateKeeperLand)
    /\ WF_vars(ParentGcBackstop)
    /\ WF_vars(DeleteRetiredKeeper)
    /\ WF_vars(ParentGcReclaim)

\* ---- Safety & Liveness Properties ----

\* Every live non-decommissioned ephemeral host still has its incarnation in `keeper`.
LiveKeeperNotLost ==
    \A i \in live : (i \notin decomm) => (keeper \notin {NoneKeeper, {}} /\ i \in keeper)

\* Once promotion completes (`cref`), `collector::abandon` never overwrites the promoted head with deleted.
PromotedHeadNotAbandoned ==
    cref => head = "uploaded"

\* Liveness (LateFairSpec): a late Create PUT from a decommissioned host on a dropped origin
\* is eventually retired and parent data reclaimed.
LateKeeperReclaimed == <>(~data)

\* ---- Reachability witnesses (violated in `Reaches*.cfg`) ----

NoSoleOwnerFastDeleteReached == ~fast_deleted
NoCasRetireAndDeleteReached == ~(cas_retired /\ crashed_retired /\ keeper = NoneKeeper)
NoAbandonConditionalHeadReached == ~abandon_raced
NoLateKeeperReclaimedReached == ~(late_landed /\ ~data)

=============================================================================
