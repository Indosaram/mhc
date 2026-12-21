---------------------------- MODULE WorkflowGraph ----------------------------
\* Formal model of maho-workflow DAG execution, dependency gating, skip
\* propagation, automatic infrastructure retries, user pause/resume, cancel,
\* and retry-from-settled-run.
\*
\* Graph topology: fork-join with Nodes = {"a", "b", "c"}, edges a -> c, b -> c.
\*   - "a" and "b" are independent wave-1 roots (run in parallel; failure of "a"
\*     does not stop "b").
\*   - "c" is a wave-2 join node depending on both "a" and "b" (starts only when
\*     both are completed; skipped once nothing is active if either failed/cancelled).
\*
\* Source mapping:
\*   crates/maho-workflow/src/state.rs         RunStatus
\*   crates/maho-workflow/src/state.rs         NodeState
\*   crates/maho-workflow/src/state.rs   attempt, infra_retries, user_paused
\*   crates/maho-workflow/src/scheduler.rs        MAX_INFRA_RETRIES
\*   crates/maho-workflow/src/scheduler.rs   pump (frontier admission, block, skip, settle)
\*   crates/maho-workflow/src/scheduler.rs   settle
\*   crates/maho-workflow/src/scheduler.rs   on_child_settled (infra retry vs terminal)
\*   crates/maho-workflow/src/scheduler.rs   redispatch
\*   crates/maho-workflow/src/scheduler_ops.rs cancel
\*   crates/maho-workflow/src/scheduler_ops.rs retry
\*   crates/maho-workflow/src/scheduler_ops.rs user_pause
\*   crates/maho-workflow/src/scheduler_ops.rs user_resume
\*   crates/maho-workflow/src/scheduler_ops.rs cancel_node
\*
\* Negative test (BugAllowStartBeforeDepsDone = TRUE):
\*   Allows PumpDispatch to start a node before all its dependencies are
\*   completed, violating InvDepOrdering.

EXTENDS Naturals, FiniteSets

CONSTANTS
    Nodes,
    MaxInfraRetries,
    MaxAttempts,
    BugAllowStartBeforeDepsDone

ASSUME Nodes = {"a", "b", "c"}
ASSUME MaxInfraRetries >= 1 /\ MaxAttempts >= 2
ASSUME BugAllowStartBeforeDepsDone \in BOOLEAN

VARIABLES
    runStatus,
    userPaused,
    nodeState,
    nodeAttempt,
    nodeInfraRetries,
    pauseCount

vars == <<runStatus, userPaused, nodeState, nodeAttempt, nodeInfraRetries, pauseCount>>

RunStatuses == {"running", "paused", "completed", "failed", "cancelled"}
TerminalRun == {"completed", "failed", "cancelled"}
NodeStates == {"pending", "blocked", "scheduled", "running", "paused",
               "completed", "failed", "cancelled", "skipped"}
TerminalNode == {"completed", "failed", "cancelled", "skipped"}
ActiveNode == {"scheduled", "running"}
RetryableNode == {"failed", "cancelled", "skipped"}

Deps(n) ==
    IF n = "c" THEN {"a", "b"} ELSE {}

AllDepsCompleted(n) ==
    \A d \in Deps(n) : nodeState[d] = "completed"

HasBadDep(n) ==
    \E d \in Deps(n) : nodeState[d] \in TerminalNode /\ nodeState[d] /= "completed"

AnyActive ==
    \E n \in Nodes : nodeState[n] \in ActiveNode

AllNodesTerminal ==
    \A n \in Nodes : nodeState[n] \in TerminalNode

AnyNodeFailed ==
    \E n \in Nodes : nodeState[n] = "failed"

TypeOK ==
    /\ runStatus \in RunStatuses
    /\ userPaused \in BOOLEAN
    /\ nodeState \in [Nodes -> NodeStates]
    /\ nodeAttempt \in [Nodes -> 1..MaxAttempts]
    /\ nodeInfraRetries \in [Nodes -> 0..MaxInfraRetries]
    /\ pauseCount \in 0..1

Init ==
    /\ runStatus = "running"
    /\ userPaused = FALSE
    /\ nodeState = [n \in Nodes |-> "pending"]
    /\ nodeAttempt = [n \in Nodes |-> 1]
    /\ nodeInfraRetries = [n \in Nodes |-> 0]
    /\ pauseCount = 0

\* scheduler.rs — admit ready frontier node
PumpDispatch(n) ==
    /\ runStatus = "running"
    /\ nodeState[n] \in {"pending", "blocked"}
    /\ (BugAllowStartBeforeDepsDone \/ AllDepsCompleted(n))
    /\ nodeState' = [nodeState EXCEPT ![n] = "running"]
    /\ UNCHANGED <<runStatus, userPaused, nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler.rs — mark waiting node blocked
PumpBlock(n) ==
    /\ runStatus = "running"
    /\ nodeState[n] = "pending"
    /\ ~AllDepsCompleted(n)
    /\ nodeState' = [nodeState EXCEPT ![n] = "blocked"]
    /\ UNCHANGED <<runStatus, userPaused, nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler.rs — when no node is active, skip downstream of non-completed
\* terminal nodes and settle the run once all nodes are terminal.
PumpSkipAndSettle ==
    /\ runStatus = "running"
    /\ ~AnyActive
    /\ LET nextNodes == [n \in Nodes |->
               IF nodeState[n] \in {"pending", "blocked"} /\ HasBadDep(n)
               THEN "skipped"
               ELSE nodeState[n]]
           allDone == \A n \in Nodes : nextNodes[n] \in TerminalNode
           anyFail == \E n \in Nodes : nextNodes[n] = "failed"
       IN /\ (nextNodes /= nodeState \/ allDone)
          /\ nodeState' = nextNodes
          /\ runStatus' = IF allDone
                          THEN (IF anyFail THEN "failed" ELSE "completed")
                          ELSE runStatus
          /\ UNCHANGED <<userPaused, nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler.rs — child completes normally
ChildComplete(n) ==
    /\ nodeState[n] = "running"
    /\ nodeState' = [nodeState EXCEPT ![n] = "completed"]
    /\ UNCHANGED <<runStatus, userPaused, nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler.rs — child fails (non-retryable or retries exhausted)
ChildFail(n) ==
    /\ nodeState[n] = "running"
    /\ nodeState' = [nodeState EXCEPT ![n] = "failed"]
    /\ UNCHANGED <<runStatus, userPaused, nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler.rs — infrastructure failure schedules automatic retry
ChildInfraFail(n) ==
    /\ nodeState[n] = "running"
    /\ runStatus /= "cancelled"
    /\ nodeInfraRetries[n] < MaxInfraRetries
    /\ nodeState' = [nodeState EXCEPT ![n] = "scheduled"]
    /\ nodeInfraRetries' = [nodeInfraRetries EXCEPT ![n] = @ + 1]
    /\ UNCHANGED <<runStatus, userPaused, nodeAttempt, pauseCount>>

\* scheduler.rs — retry timer fires
Redispatch(n) ==
    /\ nodeState[n] = "scheduled"
    /\ nodeState' = [nodeState EXCEPT ![n] =
           IF runStatus = "running" THEN "running" ELSE "pending"]
    /\ UNCHANGED <<runStatus, userPaused, nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler_ops.rs — user pauses active run
UserPause ==
    /\ runStatus = "running"
    /\ pauseCount < 1
    /\ pauseCount' = pauseCount + 1
    /\ runStatus' = "paused"
    /\ userPaused' = TRUE
    /\ nodeState' = [n \in Nodes |->
           IF nodeState[n] \in ActiveNode THEN "paused" ELSE nodeState[n]]
    /\ UNCHANGED <<nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler_ops.rs — user resumes paused run
UserResume ==
    /\ userPaused
    /\ runStatus' = "running"
    /\ userPaused' = FALSE
    /\ nodeState' = [n \in Nodes |->
           IF nodeState[n] = "paused" THEN "pending" ELSE nodeState[n]]
    /\ UNCHANGED <<nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler_ops.rs — cancel one node while user-paused (run stays paused)
CancelNodePaused(n) ==
    /\ userPaused
    /\ nodeState[n] \notin TerminalNode
    /\ nodeState' = [nodeState EXCEPT ![n] = "cancelled"]
    /\ UNCHANGED <<runStatus, userPaused, nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler_ops.rs — cancel entire non-terminal run
CancelRun ==
    /\ runStatus \in {"running", "paused"}
    /\ runStatus' = "cancelled"
    /\ userPaused' = FALSE
    /\ nodeState' = [n \in Nodes |->
           IF nodeState[n] \notin TerminalNode THEN "cancelled" ELSE nodeState[n]]
    /\ UNCHANGED <<nodeAttempt, nodeInfraRetries, pauseCount>>

\* scheduler_ops.rs — retry all retryable nodes from a settled run
RetryFailed ==
    /\ runStatus \in {"failed", "cancelled"}
    /\ \E n \in Nodes : nodeState[n] \in RetryableNode /\ nodeAttempt[n] < MaxAttempts
    /\ LET chosen == {n \in Nodes : nodeState[n] \in RetryableNode /\ nodeAttempt[n] < MaxAttempts}
       IN /\ runStatus' = "running"
          /\ nodeState' = [n \in Nodes |->
                 IF n \in chosen THEN "pending" ELSE nodeState[n]]
          /\ nodeAttempt' = [n \in Nodes |->
                 IF n \in chosen THEN nodeAttempt[n] + 1 ELSE nodeAttempt[n]]
          /\ nodeInfraRetries' = [n \in Nodes |->
                 IF n \in chosen THEN 0 ELSE nodeInfraRetries[n]]
          /\ UNCHANGED <<userPaused, pauseCount>>

\* Terminal stuttering so deadlock checking stays enabled for non-terminal states.
Done ==
    /\ runStatus \in TerminalRun
    /\ UNCHANGED vars

Next ==
    \/ \E n \in Nodes : PumpDispatch(n)
    \/ \E n \in Nodes : PumpBlock(n)
    \/ PumpSkipAndSettle
    \/ \E n \in Nodes : ChildComplete(n)
    \/ \E n \in Nodes : ChildFail(n)
    \/ \E n \in Nodes : ChildInfraFail(n)
    \/ \E n \in Nodes : Redispatch(n)
    \/ UserPause
    \/ UserResume
    \/ \E n \in Nodes : CancelNodePaused(n)
    \/ CancelRun
    \/ RetryFailed
    \/ Done

Fairness ==
    /\ \A n \in Nodes : WF_vars(PumpDispatch(n))
    /\ WF_vars(PumpSkipAndSettle)
    /\ \A n \in Nodes : WF_vars(ChildComplete(n))
    /\ \A n \in Nodes : WF_vars(Redispatch(n))
    /\ WF_vars(UserResume)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---- Safety invariants ----

InvDepOrdering ==
    \A n \in Nodes :
        nodeState[n] \in {"running", "completed"} => AllDepsCompleted(n)

InvTerminalRunAllNodesTerminal ==
    runStatus \in TerminalRun => AllNodesTerminal

\* Note: matches scheduler.rs and workflow-dag.md §3.5 literally —
\* a run with cancel_node-cancelled + skipped nodes and no failed node settles completed.
InvCompletedRunNoFailedNode ==
    runStatus = "completed" => \A n \in Nodes : nodeState[n] /= "failed"

InvPausedConsistency ==
    userPaused <=> (runStatus = "paused")

InvInfraRetryBound ==
    \A n \in Nodes : nodeInfraRetries[n] <= MaxInfraRetries

\* ---- Liveness properties ----

LivenessEventuallySettles ==
    (runStatus = "running") ~> (runStatus \in TerminalRun)

LivenessPausedResumes ==
    userPaused ~> ~userPaused

=============================================================================
