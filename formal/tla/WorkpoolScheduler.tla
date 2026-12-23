-------------------------- MODULE WorkpoolScheduler --------------------------
\* Formal model of maho-workpool lifecycle, dispatch, yield, hold/resume,
\* and aggregate delivery.
\*
\* Source mapping:
\*   crates/maho-workpool/src/model.rs    PoolStatus (Open/Closing/Cancelled)
\*   crates/maho-workpool/src/model.rs    ItemStatus
\*   crates/maho-workpool/src/model.rs  Binding (task_id, run_epoch, generation, delivered)
\*   crates/maho-workpool/src/model.rs  WorkerStatus (Busy/Idle/Paused)
\*   crates/maho-workpool/src/model.rs  AggregateState
\*   crates/maho-workpool/src/engine.rs push
\*   crates/maho-workpool/src/engine.rs close
\*   crates/maho-workpool/src/engine.rs cancel
\*   crates/maho-workpool/src/engine.rs fold_logs (guards uncertain item against locked aggregate)
\*   crates/maho-workpool/src/engine.rs yield_results (owner branch omits delivered_gen guard!)
\*   crates/maho-workpool/src/engine.rs dispatch_one
\*   crates/maho-workpool/src/engine.rs run_ended / end_run
\*   crates/maho-workpool/src/engine.rs maybe_deliver
\*   crates/maho-workpool/src/engine.rs delivery_settled
\*   crates/maho-workpool/src/engine.rs hold / release
\*
\* Negative test (BugAllowLateYieldAfterAggregate = TRUE):
\*   Models crates/maho-workpool/src/engine.rs where owner-side
\*   yield_results mutates a delivery_uncertain item even after the aggregate
\*   for the current generation has already been accepted/delivered, violating
\*   InvAggregateImmutable.

EXTENDS Naturals, FiniteSets

CONSTANTS
    Items,
    Workers,
    MaxSlots,
    MaxGen,
    MaxEpoch,
    BugAllowLateYieldAfterAggregate

ASSUME MaxSlots >= 1 /\ MaxGen >= 2 /\ MaxEpoch >= 2
ASSUME BugAllowLateYieldAfterAggregate \in BOOLEAN

VARIABLES
    poolStatus,
    generation,
    held,
    holdSeq,
    itemStatus,
    itemErrCode,
    itemWorker,
    itemEpoch,
    itemGen,
    itemDelivered,
    workerStatus,
    workerEpoch,
    workerTurns,
    workerRetired,
    aggState,
    aggGen,
    aggSnapshot

vars == <<
    poolStatus, generation, held, holdSeq,
    itemStatus, itemErrCode, itemWorker, itemEpoch, itemGen, itemDelivered,
    workerStatus, workerEpoch, workerTurns, workerRetired,
    aggState, aggGen, aggSnapshot
>>

PoolStatuses == {"open", "closing", "cancelled"}
ItemStatuses == {"queued", "assigned", "completed", "error", "cancelled"}
TerminalItem == {"completed", "error", "cancelled"}
ErrCodes == {"none", "item_missing_yield", "delivery_uncertain", "cancelled"}
WorkerStatuses == {"unstarted", "busy", "idle", "paused"}
AggStates == {"none", "in_flight", "delivered", "failed"}

ActiveWorkers == {w \in Workers : workerStatus[w] \in {"busy", "paused"}}
AllTerminal == \A i \in Items : itemStatus[i] \in TerminalItem
IsUncertain(i) == itemStatus[i] = "error" /\ itemErrCode[i] = "delivery_uncertain"
AggLocked == aggState \in {"in_flight", "delivered"} /\ aggGen = generation

TypeOK ==
    /\ poolStatus \in PoolStatuses
    /\ generation \in 1..MaxGen
    /\ held \in BOOLEAN
    /\ holdSeq \in 0..2
    /\ itemStatus \in [Items -> ItemStatuses]
    /\ itemErrCode \in [Items -> ErrCodes]
    /\ itemWorker \in [Items -> Workers \cup {"none"}]
    /\ itemEpoch \in [Items -> 0..MaxEpoch]
    /\ itemGen \in [Items -> 0..MaxGen]
    /\ itemDelivered \in [Items -> BOOLEAN]
    /\ workerStatus \in [Workers -> WorkerStatuses]
    /\ workerEpoch \in [Workers -> 0..MaxEpoch]
    /\ workerTurns \in [Workers -> 0..MaxEpoch]
    /\ workerRetired \in [Workers -> BOOLEAN]
    /\ aggState \in AggStates
    /\ aggGen \in 0..MaxGen
    /\ aggSnapshot \in [Items -> TerminalItem \cup {"none"}]

Init ==
    /\ poolStatus = "open"
    /\ generation = 1
    /\ held = FALSE
    /\ holdSeq = 0
    /\ itemStatus = [i \in Items |-> "queued"]
    /\ itemErrCode = [i \in Items |-> "none"]
    /\ itemWorker = [i \in Items |-> "none"]
    /\ itemEpoch = [i \in Items |-> 0]
    /\ itemGen = [i \in Items |-> 0]
    /\ itemDelivered = [i \in Items |-> FALSE]
    /\ workerStatus = [w \in Workers |-> "unstarted"]
    /\ workerEpoch = [w \in Workers |-> 0]
    /\ workerTurns = [w \in Workers |-> 0]
    /\ workerRetired = [w \in Workers |-> FALSE]
    /\ aggState = "none"
    /\ aggGen = 0
    /\ aggSnapshot = [i \in Items |-> "none"]

\* engine.rs — start a new worker for queued item i
DispatchNew(i, w) ==
    /\ poolStatus \in {"open", "closing"}
    /\ ~held
    /\ itemStatus[i] = "queued"
    /\ workerStatus[w] = "unstarted"
    /\ Cardinality(ActiveWorkers) < MaxSlots
    /\ itemStatus' = [itemStatus EXCEPT ![i] = "assigned"]
    /\ itemErrCode' = [itemErrCode EXCEPT ![i] = "none"]
    /\ itemWorker' = [itemWorker EXCEPT ![i] = w]
    /\ itemEpoch' = [itemEpoch EXCEPT ![i] = 1]
    /\ itemGen' = [itemGen EXCEPT ![i] = generation]
    /\ itemDelivered' = [itemDelivered EXCEPT ![i] = TRUE]
    /\ workerStatus' = [workerStatus EXCEPT ![w] = "busy"]
    /\ workerEpoch' = [workerEpoch EXCEPT ![w] = 1]
    /\ UNCHANGED <<poolStatus, generation, held, holdSeq, workerTurns, workerRetired,
                   aggState, aggGen, aggSnapshot>>

\* engine.rs — reuse an idle non-retired worker in keep_alive mode
DispatchReuse(i, w) ==
    /\ poolStatus \in {"open", "closing"}
    /\ ~held
    /\ itemStatus[i] = "queued"
    /\ workerStatus[w] = "idle"
    /\ ~workerRetired[w]
    /\ workerEpoch[w] < MaxEpoch
    /\ itemStatus' = [itemStatus EXCEPT ![i] = "assigned"]
    /\ itemErrCode' = [itemErrCode EXCEPT ![i] = "none"]
    /\ itemWorker' = [itemWorker EXCEPT ![i] = w]
    /\ itemEpoch' = [itemEpoch EXCEPT ![i] = workerEpoch[w] + 1]
    /\ itemGen' = [itemGen EXCEPT ![i] = generation]
    /\ itemDelivered' = [itemDelivered EXCEPT ![i] = TRUE]
    /\ workerStatus' = [workerStatus EXCEPT ![w] = "busy"]
    /\ workerEpoch' = [workerEpoch EXCEPT ![w] = workerEpoch[w] + 1]
    /\ UNCHANGED <<poolStatus, generation, held, holdSeq, workerTurns, workerRetired,
                   aggState, aggGen, aggSnapshot>>

\* engine.rs — host crashed/lost confirmation before binding delivered;
\* reconcile marks item error(delivery_uncertain) with binding preserved for late yield recovery.
DispatchUncertain(i, w) ==
    /\ poolStatus \in {"open", "closing"}
    /\ ~held
    /\ itemStatus[i] = "queued"
    /\ workerStatus[w] = "unstarted"
    /\ Cardinality(ActiveWorkers) < MaxSlots
    /\ itemStatus' = [itemStatus EXCEPT ![i] = "error"]
    /\ itemErrCode' = [itemErrCode EXCEPT ![i] = "delivery_uncertain"]
    /\ itemWorker' = [itemWorker EXCEPT ![i] = w]
    /\ itemEpoch' = [itemEpoch EXCEPT ![i] = 1]
    /\ itemGen' = [itemGen EXCEPT ![i] = generation]
    /\ itemDelivered' = [itemDelivered EXCEPT ![i] = FALSE]
    /\ workerStatus' = [workerStatus EXCEPT ![w] = "idle"]
    /\ workerEpoch' = [workerEpoch EXCEPT ![w] = 1]
    /\ workerRetired' = [workerRetired EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<poolStatus, generation, held, holdSeq, workerTurns,
                   aggState, aggGen, aggSnapshot>>

\* engine.rs (yield_results) and engine.rs (fold_logs)
YieldSuccess(i) ==
    /\ poolStatus /= "cancelled"
    /\ itemWorker[i] \in Workers
    /\ itemEpoch[i] = workerEpoch[itemWorker[i]]
    /\ itemGen[i] = generation
    /\ \/ itemStatus[i] = "assigned"
       \/ (IsUncertain(i) /\ (BugAllowLateYieldAfterAggregate \/ ~AggLocked))
    /\ itemStatus' = [itemStatus EXCEPT ![i] = "completed"]
    /\ itemErrCode' = [itemErrCode EXCEPT ![i] = "none"]
    /\ UNCHANGED <<poolStatus, generation, held, holdSeq,
                   itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerStatus, workerEpoch, workerTurns, workerRetired,
                   aggState, aggGen, aggSnapshot>>

\* engine.rs — worker run finishes; unreported assigned items fail
RunEnd(w) ==
    /\ workerStatus[w] \in {"busy", "paused"}
    /\ workerStatus' = [workerStatus EXCEPT ![w] = "idle"]
    /\ workerTurns' = [workerTurns EXCEPT ![w] = IF workerTurns[w] < MaxEpoch THEN workerTurns[w] + 1 ELSE workerTurns[w]]
    /\ itemStatus' = [i \in Items |->
        IF itemStatus[i] = "assigned"
           /\ itemWorker[i] = w
           /\ itemEpoch[i] = workerEpoch[w]
           /\ itemGen[i] = generation
        THEN "error"
        ELSE itemStatus[i]]
    /\ itemErrCode' = [i \in Items |->
        IF itemStatus[i] = "assigned"
           /\ itemWorker[i] = w
           /\ itemEpoch[i] = workerEpoch[w]
           /\ itemGen[i] = generation
        THEN (IF itemDelivered[i] THEN "item_missing_yield" ELSE "delivery_uncertain")
        ELSE itemErrCode[i]]
    /\ UNCHANGED <<poolStatus, generation, held, holdSeq,
                   itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerEpoch, workerRetired, aggState, aggGen, aggSnapshot>>

\* engine.rs — close
ClosePool ==
    /\ poolStatus = "open"
    /\ poolStatus' = "closing"
    /\ UNCHANGED <<generation, held, holdSeq,
                   itemStatus, itemErrCode, itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerStatus, workerEpoch, workerTurns, workerRetired,
                   aggState, aggGen, aggSnapshot>>

\* engine.rs — cancel
CancelPool ==
    /\ poolStatus /= "cancelled"
    /\ generation < MaxGen
    /\ poolStatus' = "cancelled"
    /\ generation' = generation + 1
    /\ itemStatus' = [i \in Items |->
        IF itemStatus[i] \in {"queued", "assigned"} THEN "cancelled" ELSE itemStatus[i]]
    /\ itemErrCode' = [i \in Items |->
        IF itemStatus[i] \in {"queued", "assigned"} THEN "cancelled" ELSE itemErrCode[i]]
    /\ workerRetired' = [w \in Workers |-> TRUE]
    /\ workerStatus' = [w \in Workers |->
        IF workerStatus[w] \in {"busy", "paused"} THEN "idle" ELSE workerStatus[w]]
    /\ UNCHANGED <<held, holdSeq, itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerEpoch, workerTurns, aggState, aggGen, aggSnapshot>>

\* engine.rs — hold (bounded sequence 1..2)
Hold(seq) ==
    /\ seq \in 1..2
    /\ seq > holdSeq
    /\ held' = TRUE
    /\ holdSeq' = seq
    /\ workerStatus' = [w \in Workers |->
        IF workerStatus[w] = "busy" THEN "paused" ELSE workerStatus[w]]
    /\ UNCHANGED <<poolStatus, generation,
                   itemStatus, itemErrCode, itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerEpoch, workerTurns, workerRetired, aggState, aggGen, aggSnapshot>>

\* engine.rs — release (only seq >= holdSeq releases the hold)
Release(seq) ==
    /\ held
    /\ seq \in 1..2
    /\ seq >= holdSeq
    /\ held' = FALSE
    /\ workerStatus' = [w \in Workers |->
        IF workerStatus[w] = "paused" THEN "busy" ELSE workerStatus[w]]
    /\ UNCHANGED <<poolStatus, generation, holdSeq,
                   itemStatus, itemErrCode, itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerEpoch, workerTurns, workerRetired, aggState, aggGen, aggSnapshot>>

\* engine.rs — accept aggregate (stored before host deliver)
AcceptAggregate ==
    /\ poolStatus = "closing"
    /\ AllTerminal
    /\ ~held
    /\ aggState \in {"none", "failed"}
    /\ aggState' = "in_flight"
    /\ aggGen' = generation
    /\ aggSnapshot' = itemStatus
    /\ UNCHANGED <<poolStatus, generation, held, holdSeq,
                   itemStatus, itemErrCode, itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerStatus, workerEpoch, workerTurns, workerRetired>>

\* engine.rs — host confirmed aggregate delivery
DeliverAggregateOk ==
    /\ aggState = "in_flight"
    /\ aggState' = "delivered"
    /\ UNCHANGED <<poolStatus, generation, held, holdSeq,
                   itemStatus, itemErrCode, itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerStatus, workerEpoch, workerTurns, workerRetired,
                   aggGen, aggSnapshot>>

\* engine.rs — host reported delivery failure
DeliverAggregateFail ==
    /\ aggState = "in_flight"
    /\ aggState' = "failed"
    /\ UNCHANGED <<poolStatus, generation, held, holdSeq,
                   itemStatus, itemErrCode, itemWorker, itemEpoch, itemGen, itemDelivered,
                   workerStatus, workerEpoch, workerTurns, workerRetired,
                   aggGen, aggSnapshot>>

\* Terminal stuttering so deadlock checking stays enabled for non-terminal states.
Done ==
    /\ \/ poolStatus = "cancelled"
       \/ (poolStatus = "closing" /\ AllTerminal /\ aggState \in {"delivered", "failed"})
    /\ UNCHANGED vars

Next ==
    \/ \E i \in Items, w \in Workers : DispatchNew(i, w)
    \/ \E i \in Items, w \in Workers : DispatchReuse(i, w)
    \/ \E i \in Items, w \in Workers : DispatchUncertain(i, w)
    \/ \E i \in Items : YieldSuccess(i)
    \/ \E w \in Workers : RunEnd(w)
    \/ ClosePool
    \/ CancelPool
    \/ \E seq \in 1..2 : Hold(seq)
    \/ \E seq \in 1..2 : Release(seq)
    \/ AcceptAggregate
    \/ DeliverAggregateOk
    \/ DeliverAggregateFail
    \/ Done


Fairness ==
    /\ \A i \in Items, w \in Workers : WF_vars(DispatchNew(i, w))
    /\ \A i \in Items, w \in Workers : WF_vars(DispatchReuse(i, w))
    /\ \A w \in Workers : WF_vars(RunEnd(w))
    /\ \A seq \in 1..2 : WF_vars(Release(seq))
    /\ WF_vars(AcceptAggregate)
    /\ WF_vars(DeliverAggregateOk)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---- Safety invariants ----

InvAggregateOnlyWhenClosingTerminal ==
    (aggState \in {"in_flight", "delivered"} /\ aggGen = generation) =>
        (poolStatus = "closing" /\ AllTerminal)

InvCancelledClean ==
    (poolStatus = "cancelled") =>
        \A i \in Items : itemStatus[i] \notin {"queued", "assigned"}

InvSlotBound ==
    Cardinality(ActiveWorkers) <= MaxSlots

InvAggregateImmutable ==
    AggLocked => \A i \in Items : itemStatus[i] = aggSnapshot[i]

InvNoIdleAssignedMismatch ==
    \A i \in Items :
        itemStatus[i] = "assigned" =>
            (itemWorker[i] \in Workers /\ workerStatus[itemWorker[i]] \in {"busy", "paused"})

\* ---- Liveness properties ----

LivenessClosingAllTerminal ==
    (poolStatus = "closing") ~> (AllTerminal \/ poolStatus = "cancelled")

LivenessAggSettles ==
    (aggState = "in_flight") ~> (aggState \in {"delivered", "failed"})

=============================================================================
