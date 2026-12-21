------------------------------ MODULE AgentLoop ------------------------------
(*
 * Formal model of maho-agent's execution ledger and step-commit lifecycle.
 *
 * Mapped Rust sources:
 *   - crates/maho-agent/src/execution/ledger_types.rs  (ExecutionProgress)
 *   - crates/maho-agent/src/execution/ledger_types.rs    (InterruptedReason)
 *   - crates/maho-agent/src/execution/ledger_types.rs    (ExecutionOutcome)
 *   - crates/maho-agent/src/execution/ledger_transition.rs  (settle)
 *   - crates/maho-agent/src/execution/ledger_transition.rs  (recover)
 *   - crates/maho-agent/src/execution/ledger_transition.rs (transition_execution)
 *   - crates/maho-agent/src/step_commit.rs        (StepCommitFailure, StepCommitFn)
 *   - crates/maho-agent/src/agent_loop.rs              (run_loop commit + terminate)
 *
 * Note on BugAllowDispatchWithoutRelease:
 *   When TRUE (AgentLoop_Neg.cfg), Dispatch bypasses the `progress = "released"`
 *   guard at ledger_transition.rs, violating InvDispatchRequiresRelease.
 *)
EXTENDS Naturals

CONSTANTS
    MaxTime,
    BugAllowDispatchWithoutRelease

ASSUME MaxTime \in Nat /\ MaxTime >= 2
ASSUME BugAllowDispatchWithoutRelease \in BOOLEAN

ProgressStates == {
    "admitted",
    "preparing",
    "prepared",
    "prepared_awaiting_consent",
    "released",
    "dispatched",
    "reconciling",
    "settled",
    "acked"
}

OutcomeReasons == {
    "none",
    "result",
    "blocked",
    "cancelled",
    "lease_expired",
    "hand_restarted"
}

CommitStates == {"none", "committed", "rejected"}

VARIABLES
    progress,          \* ExecutionProgress variant (ledger_types.rs)
    effectPossible,    \* entry.effect_possible (ledger_transition.rs)
    bodyDispatched,    \* entry.body_dispatched (ledger_transition.rs)
    everReleased,      \* ghost flag: entry ever passed through "released" (ledger_transition.rs)
    reconcilable,      \* entry.reconcilable (ledger_transition.rs)
    outcomeReason,     \* ExecutionOutcome variant reason (ledger_types.rs)
    outcomeHooksRan,   \* ExecutionOutcome.hooks_ran (ledger_transition.rs)
    outcomeUncertain,  \* ExecutionOutcome.uncertain (ledger_transition.rs)
    commitState,       \* StepCommitFn result (agent_loop.rs)
    eventsEmitted,     \* ghost count of post-commit tool dispatch events
    now,               \* command.now (ledger_transition.rs)
    leaseUntil,        \* entry.lease_until (ledger_transition.rs)
    reconcileUntil     \* Reconciling.until (ledger_transition.rs)

vars == <<progress, effectPossible, bodyDispatched, everReleased, reconcilable,
          outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
          eventsEmitted, now, leaseUntil, reconcileUntil>>

TypeOK ==
    /\ progress \in ProgressStates
    /\ effectPossible \in BOOLEAN
    /\ bodyDispatched \in BOOLEAN
    /\ everReleased \in BOOLEAN
    /\ reconcilable \in BOOLEAN
    /\ outcomeReason \in OutcomeReasons
    /\ outcomeHooksRan \in BOOLEAN
    /\ outcomeUncertain \in BOOLEAN
    /\ commitState \in CommitStates
    /\ eventsEmitted \in 0..1
    /\ now \in 0..MaxTime
    /\ leaseUntil \in 1..MaxTime
    /\ reconcileUntil \in 0..MaxTime

Settle(reason) ==
    /\ progress' = "settled"
    /\ outcomeReason' = reason
    /\ outcomeHooksRan' = effectPossible
    /\ outcomeUncertain' = (effectPossible \/ bodyDispatched)
    /\ UNCHANGED <<effectPossible, bodyDispatched, everReleased, reconcilable,
                   commitState, eventsEmitted, now, leaseUntil, reconcileUntil>>

Init ==
    /\ progress = "admitted"
    /\ effectPossible = FALSE
    /\ bodyDispatched = FALSE
    /\ everReleased = FALSE
    /\ reconcilable \in BOOLEAN
    /\ outcomeReason = "none"
    /\ outcomeHooksRan = FALSE
    /\ outcomeUncertain = FALSE
    /\ commitState = "none"
    /\ eventsEmitted = 0
    /\ now = 0
    /\ leaseUntil = MaxTime
    /\ reconcileUntil = 0

\* ledger_transition.rs
ExpireLease ==
    /\ progress \notin {"settled", "acked"}
    /\ now >= leaseUntil
    /\ Settle("lease_expired")

\* ledger_transition.rs
ExpireReconciling ==
    /\ progress = "reconciling"
    /\ now < leaseUntil
    /\ now >= reconcileUntil
    /\ Settle("hand_restarted")

\* ledger_transition.rs
Prepare ==
    /\ progress = "admitted"
    /\ now < leaseUntil
    /\ progress' = "preparing"
    /\ UNCHANGED <<effectPossible, bodyDispatched, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   eventsEmitted, now, leaseUntil, reconcileUntil>>

\* ledger_transition.rs
Effect ==
    /\ progress = "preparing"
    /\ ~effectPossible
    /\ now < leaseUntil
    /\ effectPossible' = TRUE
    /\ UNCHANGED <<progress, bodyDispatched, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   eventsEmitted, now, leaseUntil, reconcileUntil>>

\* ledger_transition.rs
Freeze(awaitingConsent) ==
    /\ progress = "preparing"
    /\ effectPossible
    /\ now < leaseUntil
    /\ progress' = IF awaitingConsent THEN "prepared_awaiting_consent" ELSE "prepared"
    /\ UNCHANGED <<effectPossible, bodyDispatched, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   eventsEmitted, now, leaseUntil, reconcileUntil>>

\* ledger_transition.rs
Block ==
    /\ progress = "preparing"
    /\ now < leaseUntil
    /\ progress' = "settled"
    /\ outcomeReason' = "blocked"
    /\ outcomeHooksRan' = effectPossible
    /\ outcomeUncertain' = FALSE
    /\ UNCHANGED <<effectPossible, bodyDispatched, everReleased, reconcilable,
                   commitState, eventsEmitted, now, leaseUntil, reconcileUntil>>

\* ledger_transition.rs
Consent ==
    /\ progress = "prepared_awaiting_consent"
    /\ now < leaseUntil
    /\ progress' = "prepared"
    /\ UNCHANGED <<effectPossible, bodyDispatched, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   eventsEmitted, now, leaseUntil, reconcileUntil>>

\* ledger_transition.rs
Release ==
    /\ progress = "prepared"
    /\ now < leaseUntil
    /\ progress' = "released"
    /\ everReleased' = TRUE
    /\ UNCHANGED <<effectPossible, bodyDispatched, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   eventsEmitted, now, leaseUntil, reconcileUntil>>

\* ledger_transition.rs
Dispatch ==
    /\ ~bodyDispatched
    /\ now < leaseUntil
    /\ IF BugAllowDispatchWithoutRelease
       THEN progress \in {"prepared", "released"}
       ELSE progress = "released"
    /\ bodyDispatched' = TRUE
    /\ progress' = "dispatched"
    /\ UNCHANGED <<effectPossible, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   eventsEmitted, now, leaseUntil, reconcileUntil>>

\* ledger_transition.rs
FinishResult ==
    /\ progress \in {"dispatched", "reconciling"}
    /\ now < leaseUntil
    /\ (progress = "reconciling" => now < reconcileUntil)
    /\ progress' = "settled"
    /\ outcomeReason' = "result"
    /\ outcomeHooksRan' = effectPossible
    /\ outcomeUncertain' = FALSE
    /\ UNCHANGED <<effectPossible, bodyDispatched, everReleased, reconcilable,
                   commitState, eventsEmitted, now, leaseUntil, reconcileUntil>>

\* ledger_transition.rs
Cancel ==
    /\ progress \notin {"settled", "acked"}
    /\ now < leaseUntil
    /\ Settle("cancelled")

\* ledger_transition.rs
Abort ==
    /\ progress \notin {"settled", "acked"}
    /\ ~bodyDispatched
    /\ now < leaseUntil
    /\ Settle("cancelled")

\* ledger_transition.rs (recover)
Restart ==
    /\ progress \notin {"settled", "acked"}
    /\ now < leaseUntil
    /\ CASE progress \in {"admitted", "preparing"} ->
                Settle("hand_restarted")
         [] progress = "dispatched" ->
                IF reconcilable
                THEN /\ progress' = "reconciling"
                     /\ reconcileUntil' = IF leaseUntil <= now + 1 THEN leaseUntil ELSE now + 1
                     /\ UNCHANGED <<effectPossible, bodyDispatched, everReleased, reconcilable,
                                    outcomeReason, outcomeHooksRan, outcomeUncertain,
                                    commitState, eventsEmitted, now, leaseUntil>>
                ELSE Settle("hand_restarted")
         [] progress = "reconciling" ->
                IF now >= reconcileUntil
                THEN Settle("hand_restarted")
                ELSE UNCHANGED vars
         [] OTHER ->
                UNCHANGED vars

\* ledger_transition.rs
Ack ==
    /\ progress = "settled"
    /\ progress' = "acked"
    /\ UNCHANGED <<effectPossible, bodyDispatched, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   eventsEmitted, now, leaseUntil, reconcileUntil>>

\* step_commit.rs, agent_loop.rs
CommitStep(res) ==
    /\ commitState = "none"
    /\ progress = "admitted"
    /\ commitState' = res
    /\ UNCHANGED <<progress, effectPossible, bodyDispatched, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, eventsEmitted,
                   now, leaseUntil, reconcileUntil>>

EmitPostCommitToolEvent ==
    /\ commitState = "committed"
    /\ eventsEmitted = 0
    /\ eventsEmitted' = 1
    /\ UNCHANGED <<progress, effectPossible, bodyDispatched, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   now, leaseUntil, reconcileUntil>>

Tick ==
    /\ now < MaxTime
    /\ now' = now + 1
    /\ UNCHANGED <<progress, effectPossible, bodyDispatched, everReleased, reconcilable,
                   outcomeReason, outcomeHooksRan, outcomeUncertain, commitState,
                   eventsEmitted, leaseUntil, reconcileUntil>>

TerminalStutter ==
    /\ progress = "acked"
    /\ UNCHANGED vars

Next ==
    \/ ExpireLease
    \/ ExpireReconciling
    \/ Prepare
    \/ Effect
    \/ Freeze(FALSE)
    \/ Freeze(TRUE)
    \/ Block
    \/ Consent
    \/ Release
    \/ Dispatch
    \/ FinishResult
    \/ Cancel
    \/ Abort
    \/ Restart
    \/ Ack
    \/ CommitStep("committed")
    \/ CommitStep("rejected")
    \/ EmitPostCommitToolEvent
    \/ Tick
    \/ TerminalStutter

Fairness ==
    /\ WF_vars(Tick)
    /\ WF_vars(ExpireLease)
    /\ WF_vars(ExpireReconciling)
    /\ WF_vars(Ack)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---- Safety Invariants ----
InvDispatchRequiresRelease ==
    bodyDispatched => everReleased

InvFreezeRequiresEffect ==
    progress \in {"prepared", "prepared_awaiting_consent", "released", "dispatched", "reconciling"}
        => effectPossible

InvSettledUncertainSound ==
    (progress = "settled" /\ outcomeReason \in {"cancelled", "lease_expired", "hand_restarted"})
        => (outcomeUncertain = (effectPossible \/ bodyDispatched))

InvSettledHooksRanSound ==
    progress = "settled" => (outcomeHooksRan = effectPossible)

InvAckedHasOutcome ==
    progress = "acked" => (outcomeReason /= "none")

InvNoPostCommitEventOnReject ==
    commitState = "rejected" => (eventsEmitted = 0)

InvReconcilingOnlyIfReconcilable ==
    progress = "reconciling" => reconcilable

\* ---- Liveness Properties ----
LivenessEventuallySettledOrAcked ==
    <>(progress \in {"settled", "acked"})

LivenessSettledEventuallyAcked ==
    [](progress = "settled" => <>(progress = "acked"))
=============================================================================
