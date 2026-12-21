------------------------- MODULE UltraworkLoop -------------------------
(*
 * Formal model of the per-session arming, directive delivery, compaction
 * re-arm, context-replay restoration, and todo-advisory latch state machine
 * in `crates/maho-ultrawork/src/`.
 *
 * Rust source mapping:
 *   - state.rs       SessionArming { armed, compaction_pending, revision }
 *   - state.rs      PendingDirective { full, mass }
 *   - state.rs      Entry { arming, todo_reminded, pending }
 *   - state.rs  Sessions::mark_armed_at
 *   - state.rs      Sessions::restore_arming_from_context
 *   - state.rs      Sessions::mark_compact_rearm
 *   - state.rs     Sessions::set_pending
 *   - state.rs    Sessions::take_pending
 *   - state.rs    Sessions::latch_todo_reminder
 *   - classify.rs   stage_for
 *   - classify.rs classify_with_session_role
 *   - engine.rs    Engine::on_input_for_variant
 *   - engine.rs   Engine::on_turn_start_for_variant
 *   - engine.rs   Engine::on_compaction
 *   - engine.rs   Engine::on_tool_result
 *   - extension.rs EventKind::Context -> restore_arming_from_context
 *)

EXTENDS Naturals

CONSTANTS
    MaxRev,                      \* Maximum contract revision (e.g. 2)
    MaxCompacts,                 \* Bound on accepted compactions for finite BFS
    BugContextOverridesCompaction \* TRUE removes the compaction_pending guard in restore_arming_from_context

VARIABLES
    armed,               \* Entry.arming.armed
    compactionPending,   \* Entry.arming.compaction_pending
    revision,            \* 0 = None, 1..MaxRev = Some(revision)
    curRev,              \* crate::contract_revision()
    pendingKind,         \* "none" | "reminder" | "full"
    pendingMass,         \* PendingDirective.mass
    todoReminded,        \* Entry.todo_reminded
    compactCount,        \* Accepted compactions performed so far
    compactionUndone     \* Witness: ContextReplay cleared compactionPending

vars == <<
    armed, compactionPending, revision, curRev,
    pendingKind, pendingMass, todoReminded,
    compactCount, compactionUndone
>>

TypeOK ==
    /\ armed \in BOOLEAN
    /\ compactionPending \in BOOLEAN
    /\ revision \in 0..MaxRev
    /\ curRev \in 1..MaxRev
    /\ pendingKind \in {"none", "reminder", "full"}
    /\ pendingMass \in BOOLEAN
    /\ todoReminded \in BOOLEAN
    /\ compactCount \in 0..MaxCompacts
    /\ compactionUndone \in BOOLEAN

Init ==
    /\ armed = FALSE
    /\ compactionPending = FALSE
    /\ revision = 0
    /\ curRev = 1
    /\ pendingKind = "none"
    /\ pendingMass = FALSE
    /\ todoReminded = FALSE
    /\ compactCount = 0
    /\ compactionUndone = FALSE

\* classify.rs stage_for(snapshot)
StageIsFull ==
    IF armed /\ revision # curRev THEN TRUE
    ELSE IF armed THEN FALSE
    ELSE TRUE  \* CompactRearm or Initial

\* state.rs merge PendingDirective with logical OR
MergedKind(prev, nextFull) ==
    IF prev = "full" \/ nextFull THEN "full" ELSE "reminder"

\* engine.rs on_input_for_variant (effective visible keyword, non-streaming)
InputKeyword(mass) ==
    LET full == StageIsFull
    IN
        /\ armed' = TRUE
        /\ compactionPending' = FALSE
        /\ revision' = curRev
        /\ pendingKind' = MergedKind(pendingKind, full)
        /\ pendingMass' = (pendingMass \/ mass)
        /\ UNCHANGED <<curRev, todoReminded, compactCount, compactionUndone>>

\* engine.rs already_delivered (/skill:ultrawork or embedded directive)
InputAlreadyDelivered ==
    /\ armed' = TRUE
    /\ compactionPending' = FALSE
    /\ revision' = curRev
    /\ UNCHANGED <<curRev, pendingKind, pendingMass, todoReminded, compactCount, compactionUndone>>

\* engine.rs on_turn_start_for_variant(preview = TRUE)
TurnStartPreview ==
    /\ pendingKind # "none"
    /\ UNCHANGED vars

\* engine.rs on_turn_start_for_variant(preview = FALSE)
TurnStartConsume ==
    /\ pendingKind # "none"
    /\ pendingKind' = "none"
    /\ pendingMass' = FALSE
    /\ UNCHANGED <<armed, compactionPending, revision, curRev, todoReminded, compactCount, compactionUndone>>

\* engine.rs on_compaction + state.rs mark_compact_rearm
CompactAccepted ==
    /\ (armed \/ compactionPending)
    /\ compactCount < MaxCompacts
    /\ armed' = FALSE
    /\ compactionPending' = TRUE
    /\ todoReminded' = FALSE
    /\ compactCount' = compactCount + 1
    /\ UNCHANGED <<revision, curRev, pendingKind, pendingMass, compactionUndone>>

\* state.rs restore_arming_from_context (extension.rs)
ContextReplay ==
    IF BugContextOverridesCompaction THEN
        /\ ~(armed /\ revision = curRev)
        /\ compactionUndone' = (compactionUndone \/ compactionPending)
        /\ armed' = TRUE
        /\ compactionPending' = FALSE
        /\ revision' = curRev
        /\ UNCHANGED <<curRev, pendingKind, pendingMass, todoReminded, compactCount>>
    ELSE
        /\ ~(compactionPending \/ (armed /\ revision = curRev))
        /\ armed' = TRUE
        /\ compactionPending' = FALSE
        /\ revision' = curRev
        /\ UNCHANGED <<curRev, pendingKind, pendingMass, todoReminded, compactCount, compactionUndone>>

\* engine.rs on_tool_result (todo init/append, not error, not disabled)
TodoToolResult ==
    /\ (armed \/ compactionPending)
    /\ ~todoReminded
    /\ todoReminded' = TRUE
    /\ UNCHANGED <<armed, compactionPending, revision, curRev, pendingKind, pendingMass, compactCount, compactionUndone>>

\* Contract revision bump (models process upgrade / contract text change)
BumpContractRevision ==
    /\ curRev < MaxRev
    /\ curRev' = curRev + 1
    /\ UNCHANGED <<armed, compactionPending, revision, pendingKind, pendingMass, todoReminded, compactCount, compactionUndone>>

Next ==
    \/ InputKeyword(FALSE)
    \/ InputKeyword(TRUE)
    \/ InputAlreadyDelivered
    \/ TurnStartPreview
    \/ TurnStartConsume
    \/ CompactAccepted
    \/ ContextReplay
    \/ TodoToolResult
    \/ BumpContractRevision

Fairness ==
    /\ WF_vars(TurnStartConsume)
    /\ WF_vars(InputKeyword(FALSE))

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety invariants
InvExclusiveArming ==
    ~(armed /\ compactionPending)

InvArmedHasRevision ==
    armed => revision >= 1

InvPendingRequiresActive ==
    (pendingKind # "none") => (armed \/ compactionPending)

InvPendingMassRequiresPending ==
    pendingMass => (pendingKind # "none")

InvTodoLatchRequiresActive ==
    todoReminded => (armed \/ compactionPending)

InvCompactionNotUndone ==
    ~compactionUndone

InvRevisionMonotonicBound ==
    /\ revision <= curRev
    /\ curRev <= MaxRev

\* Liveness properties
LivenessPendingDrains ==
    (pendingKind # "none") ~> (pendingKind = "none")

LivenessCompactionRearms ==
    compactionPending ~> armed

=============================================================================
