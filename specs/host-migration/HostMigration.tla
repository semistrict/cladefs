------------------------- MODULE HostMigration -------------------------
EXTENDS Naturals
CONSTANT Rules
AllRules == {"writer", "commit", "complete", "recheck", "synced", "accepted", "installed", "bound", "allRAM", "sealed"}

\* Two VMs. One persistent group stands for a disk and a SQLite cell.
\* Only the first has a tail. Neither needs to transfer a cold base.
VM == {1, 2}
Cells == {1, 2}
Tail == {1}
Stale == {0}
VARIABLES writer, recovered, decision, copied, synced, installed, ram, receipts, sealed, retired, live
vars == <<writer, recovered, decision, copied, synced, installed, ram, receipts, sealed, retired, live>>
Init ==
    /\ writer = 1 /\ recovered \in {0, 1, 2}
    /\ decision = "running" /\ copied = {} /\ synced = {} /\ installed = {}
    /\ ram = {} /\ receipts = {} /\ live = VM
    /\ sealed = FALSE /\ retired = FALSE

\* Live staging may already match or go stale because of another commit,
\* an upload, or a local file being rewritten. It confers no ownership.
PreCopy ==
    /\ decision = "running" /\ copied' \in {Tail, Stale}
    /\ UNCHANGED <<writer, recovered, decision, synced, installed, ram, receipts, sealed, retired, live>>
Quiesce ==
    /\ decision = "running" /\ decision' = "quiesced"
    /\ UNCHANGED <<writer, recovered, copied, synced, installed, ram, receipts, sealed, retired, live>>
\* Quiesce observed writer 1 at commit 1. Close can advance the log.
\* A force-drop or other take can preserve the token while changing writer.
Take ==
    /\ decision = "quiesced" /\ writer = 1 /\ writer' = 2
    /\ UNCHANGED <<recovered, decision, copied, synced, installed, ram, receipts, sealed, retired, live>>
Reserve ==
    /\ decision = "quiesced"
    /\ ("writer" \in Rules => writer = 1)
    /\ ("commit" \in Rules => recovered >= 1)
    /\ decision' = "reserved"
    /\ UNCHANGED <<writer, recovered, copied, synced, installed, ram, receipts, sealed, retired, live>>
Copy ==
    /\ decision = "reserved" /\ copied' = Tail
    /\ UNCHANGED <<writer, recovered, decision, synced, installed, ram, receipts, sealed, retired, live>>
Sync ==
    /\ decision = "reserved" /\ synced' = copied
    /\ UNCHANGED <<writer, recovered, decision, copied, installed, ram, receipts, sealed, retired, live>>
Decide ==
    /\ decision = "reserved"
    /\ decision' \in {"accept", "abort"}
    /\ decision' = "accept" =>
        /\ ("complete" \in Rules => copied # {})
        /\ ("recheck" \in Rules => copied # Stale)
        /\ ("synced" \in Rules => synced = copied)
    /\ UNCHANGED <<writer, recovered, copied, synced, installed, ram, receipts, sealed, retired, live>>
\* Crash loses unsynced bytes. The decision and already published directories
\* survive. A lost reply leaves the same state, so retry can install the rest.
Restart ==
    /\ copied' = synced
    /\ UNCHANGED <<writer, recovered, decision, synced, installed, ram, receipts, sealed, retired, live>>
Install(c) ==
    /\ ("accepted" \in Rules => decision = "accept")
    /\ installed' = installed \cup {c}
    /\ UNCHANGED <<writer, recovered, decision, copied, synced, ram, receipts, sealed, retired, live>>
Drain(v) ==
    /\ ram' = ram \cup {v}
    /\ UNCHANGED <<writer, recovered, decision, copied, synced, installed, receipts, sealed, retired, live>>
Receipt(v) ==
    /\ ("bound" \in Rules => v \in ram)
    /\ receipts' = receipts \cup {v}
    /\ UNCHANGED <<writer, recovered, decision, copied, synced, installed, ram, sealed, retired, live>>
Finish ==
    /\ decision = "accept"
    /\ ("installed" \in Rules => installed = Cells)
    /\ ("allRAM" \in Rules => live \subseteq receipts)
    /\ sealed' = ("sealed" \in Rules) /\ retired' = TRUE
    /\ UNCHANGED <<writer, recovered, decision, copied, synced, installed, ram, receipts, live>>
Admit ==
    /\ ~sealed /\ live' = live \cup {3}
    /\ UNCHANGED <<writer, recovered, decision, copied, synced, installed, ram, receipts, sealed, retired>>
Next == PreCopy \/ Quiesce \/ Take \/ Reserve \/ Copy \/ Sync \/ Decide \/ Restart \/ Finish \/ Admit
        \/ (\E c \in Cells : Install(c))
        \/ (\E v \in VM : Drain(v) \/ Receipt(v))
Spec == Init /\ [][Next]_vars
NoStaleStage == ~(decision = "reserved" /\ copied = Stale)
Continuity == decision \notin {"running", "quiesced"} => (writer = 1 /\ recovered >= 1)
NoTake == writer = 1
NoAdvance == ~(retired /\ recovered = 2)
Durable == decision = "accept" => synced = Tail
Exclusive == installed # {} => decision = "accept"
Independent == retired => (installed = Cells /\ live \subseteq ram /\ synced = Tail)
NoRetirement == ~retired
NoAbort == decision # "abort"
=======================================================================
