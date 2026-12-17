------------------------- MODULE HostMigration -------------------------
EXTENDS Naturals
CONSTANT Rules
AllRules == {"complete", "synced", "accepted", "installed", "bound", "allRAM", "sealed"}

\* Two VMs. One persistent group stands for a disk and a SQLite cell.
\* Only the first has a tail. Neither needs to transfer a cold base.
VM == {1, 2}
Cells == {1, 2}
Tail == {1}
VARIABLES decision, copied, synced, installed, ram, receipts, sealed, retired, live
vars == <<decision, copied, synced, installed, ram, receipts, sealed, retired, live>>
Init ==
    /\ decision = "reserved" /\ copied = {} /\ synced = {} /\ installed = {}
    /\ ram = {} /\ receipts = {} /\ live = VM
    /\ sealed = FALSE /\ retired = FALSE

Copy ==
    /\ decision = "reserved" /\ copied' = Tail
    /\ UNCHANGED <<decision, synced, installed, ram, receipts, sealed, retired, live>>
Sync ==
    /\ decision = "reserved" /\ synced' = copied
    /\ UNCHANGED <<decision, copied, installed, ram, receipts, sealed, retired, live>>
Decide ==
    /\ decision = "reserved"
    /\ decision' \in {"accept", "abort"}
    /\ decision' = "accept" =>
        /\ ("complete" \in Rules => copied = Tail)
        /\ ("synced" \in Rules => synced = copied)
    /\ UNCHANGED <<copied, synced, installed, ram, receipts, sealed, retired, live>>
\* Crash loses unsynced bytes. The decision and already published directories
\* survive. A lost reply leaves the same state, so retry can install the rest.
Restart ==
    /\ copied' = synced
    /\ UNCHANGED <<decision, synced, installed, ram, receipts, sealed, retired, live>>
Install(c) ==
    /\ ("accepted" \in Rules => decision = "accept")
    /\ installed' = installed \cup {c}
    /\ UNCHANGED <<decision, copied, synced, ram, receipts, sealed, retired, live>>
Drain(v) ==
    /\ ram' = ram \cup {v}
    /\ UNCHANGED <<decision, copied, synced, installed, receipts, sealed, retired, live>>
Receipt(v) ==
    /\ ("bound" \in Rules => v \in ram)
    /\ receipts' = receipts \cup {v}
    /\ UNCHANGED <<decision, copied, synced, installed, ram, sealed, retired, live>>
Finish ==
    /\ decision = "accept"
    /\ ("installed" \in Rules => installed = Cells)
    /\ ("allRAM" \in Rules => live \subseteq receipts)
    /\ sealed' = ("sealed" \in Rules) /\ retired' = TRUE
    /\ UNCHANGED <<decision, copied, synced, installed, ram, receipts, live>>
Admit ==
    /\ ~sealed /\ live' = live \cup {3}
    /\ UNCHANGED <<decision, copied, synced, installed, ram, receipts, sealed, retired>>
Next == Copy \/ Sync \/ Decide \/ Restart \/ Finish \/ Admit
        \/ (\E c \in Cells : Install(c))
        \/ (\E v \in VM : Drain(v) \/ Receipt(v))
Spec == Init /\ [][Next]_vars
Durable == decision = "accept" => synced = Tail
Exclusive == installed # {} => decision = "accept"
Independent == retired => (installed = Cells /\ live \subseteq ram /\ synced = Tail)
NoRetirement == ~retired
NoAbort == decision # "abort"
=======================================================================
