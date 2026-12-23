----------------------------- MODULE CoreSession -----------------------------
(*
 * Formal model of maho-core's session lifecycle reducer, write fence, and
 * work barrier coordination.
 *
 * Mapped Rust sources:
 *   - crates/maho-core/src/session_lifecycle_types.rs
 *       (SessionLifecycleState, LifecycleHoldKind)
 *   - crates/maho-core/src/session_lifecycle_reducer.rs
 *       (lifecycle_state, lifecycle_terminal)
 *   - crates/maho-core/src/session_write_fence.rs
 *       (read_session_fence, advance_session_fence, SessionWriteFence::{opened, assert_owned})
 *   - crates/maho-core/src/session_work_barrier.rs
 *       (SessionWorkBarrier::{has_active_work, begin, finish}, SessionWorkGuard)
 *
 * Note on BugBarrierStoreZeroRace:
 *   The lost update finish() had before it became one compare-and-swap:
 *     1. Writer A calls finish() when active_work_depth == 1:
 *        fetch_sub(1) sets depth 1 -> 0 (previous = 1).
 *     2. Writer B calls begin():
 *        fetch_add(1) sets depth 0 -> 1.
 *     3. Writer A executes `active_work_depth.store(0, SeqCst)`,
 *        clobbering Writer B's live guard back to 0 and firing on_active_change().
 *   In CoreSession.cfg (FALSE), finish is the atomic release the code now has.
 *   In CoreSession_Neg.cfg (TRUE), the split fetch_sub / store(0) violates
 *   InvBarrierDepthMatchesGuards and InvBarrierNoEarlyWake.
 *)
EXTENDS Integers, FiniteSets

CONSTANTS
    Writers,
    MaxFence,
    BugBarrierStoreZeroRace

ASSUME Writers /= {} /\ IsFiniteSet(Writers)
ASSUME MaxFence \in Nat /\ MaxFence >= 1
ASSUME BugBarrierStoreZeroRace \in BOOLEAN

VARIABLES
    \* Lifecycle facts (session_lifecycle_reducer.rs)
    running,            \* facts.running
    stopHeld,           \* SessionHold or InheritedHold present
    humanWait,          \* !facts.waits.human.is_empty()
    childWait,          \* facts.waits.children > 0
    failed,             \* facts.failure.is_some()
    \* Write fence (session_write_fence.rs)
    diskFence,          \* token in <session file>.fence
    seenToken,          \* [Writers -> {-1} \cup 0..MaxFence], -1 = None
    fenced,             \* [Writers -> BOOLEAN]
    staleWriteDetected, \* ghost flag: assert_owned succeeded with stale token
    wroteAfterFenced,   \* ghost flag: assert_owned succeeded while fenced[w]
    \* Work barrier (session_work_barrier.rs)
    heldGuards,         \* subset of Writers holding an unfinished SessionWorkGuard
    activeWorkDepth,    \* active_work_depth atomic counter
    finishPending       \* [Writers -> BOOLEAN] between fetch_sub and store(0)

vars == <<running, stopHeld, humanWait, childWait, failed,
          diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
          heldGuards, activeWorkDepth, finishPending>>

\* Exact translation of session_lifecycle_reducer.rs (SessionRole::Root)
LifecycleState ==
    IF stopHeld THEN "paused"
    ELSE IF humanWait THEN "waiting_human"
    ELSE IF running THEN "running"
    ELSE IF childWait THEN "waiting_children"
    ELSE IF failed THEN "failed"
    ELSE "done"

\* Exact translation of session_lifecycle_reducer.rs
LifecycleTerminal(s) == s \in {"done", "failed", "cancelled"}

TypeOK ==
    /\ running \in BOOLEAN
    /\ stopHeld \in BOOLEAN
    /\ humanWait \in BOOLEAN
    /\ childWait \in BOOLEAN
    /\ failed \in BOOLEAN
    /\ diskFence \in 0..MaxFence
    /\ seenToken \in [Writers -> ({-1} \cup (0..MaxFence))]
    /\ fenced \in [Writers -> BOOLEAN]
    /\ staleWriteDetected \in BOOLEAN
    /\ wroteAfterFenced \in BOOLEAN
    /\ heldGuards \subseteq Writers
    /\ activeWorkDepth \in 0..Cardinality(Writers)
    /\ finishPending \in [Writers -> BOOLEAN]

Init ==
    /\ running = TRUE
    /\ stopHeld \in BOOLEAN
    /\ humanWait \in BOOLEAN
    /\ childWait = FALSE
    /\ failed = FALSE
    /\ diskFence = 0
    /\ seenToken = [w \in Writers |-> -1]
    /\ fenced = [w \in Writers |-> FALSE]
    /\ staleWriteDetected = FALSE
    /\ wroteAfterFenced = FALSE
    /\ heldGuards = {}
    /\ activeWorkDepth = 0
    /\ finishPending = [w \in Writers |-> FALSE]

\* ---- Lifecycle transitions ----
ReleaseHold ==
    /\ stopHeld
    /\ stopHeld' = FALSE
    /\ UNCHANGED <<running, humanWait, childWait, failed,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   heldGuards, activeWorkDepth, finishPending>>

ClearHumanWait ==
    /\ humanWait
    /\ humanWait' = FALSE
    /\ UNCHANGED <<running, stopHeld, childWait, failed,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   heldGuards, activeWorkDepth, finishPending>>

ClearChildWait ==
    /\ childWait
    /\ childWait' = FALSE
    /\ UNCHANGED <<running, stopHeld, humanWait, failed,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   heldGuards, activeWorkDepth, finishPending>>

StopRunning ==
    /\ running
    /\ ~stopHeld
    /\ ~humanWait
    /\ running' = FALSE
    /\ UNCHANGED <<stopHeld, humanWait, childWait, failed,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   heldGuards, activeWorkDepth, finishPending>>

MarkFailed ==
    /\ running
    /\ ~failed
    /\ failed' = TRUE
    /\ running' = FALSE
    /\ UNCHANGED <<stopHeld, humanWait, childWait,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   heldGuards, activeWorkDepth, finishPending>>

\* ---- Write fence transitions (session_write_fence.rs) ----
AdvanceFence ==
    /\ diskFence < MaxFence
    /\ diskFence' = diskFence + 1
    /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                   seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   heldGuards, activeWorkDepth, finishPending>>

FenceOpen(w) ==
    /\ seenToken[w] = -1
    /\ seenToken' = [seenToken EXCEPT ![w] = diskFence]
    /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                   diskFence, fenced, staleWriteDetected, wroteAfterFenced,
                   heldGuards, activeWorkDepth, finishPending>>

FenceAssertOwnedWrite(w) ==
    IF fenced[w] THEN
        \* session_write_fence.rs: permanently refused
        UNCHANGED vars
    ELSE IF seenToken[w] = -1 THEN
        \* session_write_fence.rs: adopt on first assert
        /\ seenToken' = [seenToken EXCEPT ![w] = diskFence]
        /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                       diskFence, fenced, staleWriteDetected, wroteAfterFenced,
                       heldGuards, activeWorkDepth, finishPending>>
    ELSE IF seenToken[w] = diskFence THEN
        \* session_write_fence.rs: write permitted
        /\ staleWriteDetected' = (staleWriteDetected \/ (seenToken[w] # diskFence))
        /\ wroteAfterFenced' = (wroteAfterFenced \/ fenced[w])
        /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                       diskFence, seenToken, fenced,
                       heldGuards, activeWorkDepth, finishPending>>
    ELSE
        \* session_write_fence.rs: token mismatch => fence permanently
        /\ fenced' = [fenced EXCEPT ![w] = TRUE]
        /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                       diskFence, seenToken, staleWriteDetected, wroteAfterFenced,
                       heldGuards, activeWorkDepth, finishPending>>

\* ---- Work barrier transitions (session_work_barrier.rs) ----
BarrierBegin(w) ==
    /\ ~LifecycleTerminal(LifecycleState)
    /\ w \notin heldGuards
    /\ activeWorkDepth < Cardinality(Writers)
    /\ heldGuards' = heldGuards \cup {w}
    /\ activeWorkDepth' = activeWorkDepth + 1
    /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   finishPending>>

BarrierFinishAtomic(w) ==
    /\ ~BugBarrierStoreZeroRace
    /\ w \in heldGuards
    /\ activeWorkDepth > 0
    /\ heldGuards' = heldGuards \ {w}
    /\ activeWorkDepth' = activeWorkDepth - 1
    /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   finishPending>>

\* Models split fetch_sub and store(0) when previous == 1
BarrierFinishSub(w) ==
    /\ BugBarrierStoreZeroRace
    /\ w \in heldGuards
    /\ ~finishPending[w]
    /\ activeWorkDepth > 0
    /\ heldGuards' = heldGuards \ {w}
    /\ activeWorkDepth' = activeWorkDepth - 1
    /\ finishPending' = [finishPending EXCEPT ![w] = (activeWorkDepth = 1)]
    /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced>>

BarrierFinishStoreZero(w) ==
    /\ BugBarrierStoreZeroRace
    /\ finishPending[w]
    /\ activeWorkDepth' = 0
    /\ finishPending' = [finishPending EXCEPT ![w] = FALSE]
    /\ UNCHANGED <<running, stopHeld, humanWait, childWait, failed,
                   diskFence, seenToken, fenced, staleWriteDetected, wroteAfterFenced,
                   heldGuards>>

TerminalStutter ==
    /\ LifecycleTerminal(LifecycleState)
    /\ activeWorkDepth = 0
    /\ heldGuards = {}
    /\ UNCHANGED vars

Next ==
    \/ ReleaseHold
    \/ ClearHumanWait
    \/ ClearChildWait
    \/ StopRunning
    \/ MarkFailed
    \/ AdvanceFence
    \/ \E w \in Writers :
        \/ FenceOpen(w)
        \/ FenceAssertOwnedWrite(w)
        \/ BarrierBegin(w)
        \/ BarrierFinishAtomic(w)
        \/ BarrierFinishSub(w)
        \/ BarrierFinishStoreZero(w)
    \/ TerminalStutter

Fairness ==
    /\ WF_vars(ReleaseHold)
    /\ WF_vars(ClearHumanWait)
    /\ WF_vars(ClearChildWait)
    /\ WF_vars(StopRunning)
    /\ \A w \in Writers : WF_vars(BarrierFinishAtomic(w))
    /\ \A w \in Writers : WF_vars(BarrierFinishSub(w))
    /\ \A w \in Writers : WF_vars(BarrierFinishStoreZero(w))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---- Safety Invariants ----
InvLifecyclePrecedence ==
    /\ (stopHeld => LifecycleState = "paused")
    /\ ((~stopHeld /\ humanWait) => LifecycleState = "waiting_human")
    /\ ((~stopHeld /\ ~humanWait /\ running) => LifecycleState = "running")

InvTerminalNotRunning ==
    LifecycleTerminal(LifecycleState) => (~running /\ ~stopHeld /\ ~humanWait /\ ~childWait)

InvNoStaleWrite ==
    ~staleWriteDetected

InvFencedNeverWrites ==
    ~wroteAfterFenced

InvBarrierDepthMatchesGuards ==
    activeWorkDepth = Cardinality(heldGuards)

InvBarrierNoEarlyWake ==
    (heldGuards /= {}) => (activeWorkDepth > 0)

\* ---- Liveness Properties ----
LivenessLifecycleSettles ==
    <>(LifecycleTerminal(LifecycleState))

LivenessBarrierDrains ==
    [](activeWorkDepth > 0 => <>(activeWorkDepth = 0))
=============================================================================
