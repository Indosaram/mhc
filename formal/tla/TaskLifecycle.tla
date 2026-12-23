--------------------------- MODULE TaskLifecycle ---------------------------
\* Formal model of the delegated task lifecycle and concurrent control state
\* machine in `crates/maho-task/src/`.
\*
\* Source mapping (exact file:line references):
\* - `crates/maho-task/src/record.rs`     TaskStatus enum
\* - `crates/maho-task/src/record.rs`    TaskStatus::is_active()
\* - `crates/maho-task/src/record.rs`  reconcile(record, owned_here)
\* - `crates/maho-task/src/manager.rs`   Live { cancel, done, generation }
\* - `crates/maho-task/src/manager.rs` get() live_before/after guard
\* - `crates/maho-task/src/manager.rs` start() -> Queued -> launch()
\* - `crates/maho-task/src/manager.rs` resume() -> prepare_next_run -> launch()
\* - `crates/maho-task/src/manager.rs` launch() generation guard on live.remove
\* - `crates/maho-task/src/manager.rs` execute() semaphore slot -> Running
\* - `crates/maho-task/src/manager.rs` finish() -> Cancelled/Completed/Failed
\* - `crates/maho-task/src/manager.rs` follow_up() -> pending_messages -> Queued
\* - `crates/maho-task/src/manager.rs` cancel() live token or orphan record
\* - `crates/maho-task/src/control.rs` send() queue / steer / revive
\* - `crates/maho-task/src/control.rs` cancel() cancelling map + CancelToken
\*
\* Not modelled: resume() checking the status outside update(), and send() racing cancel()
\* between its `cancelling` check and its `busy` mark. The model takes both as one step.

EXTENDS Integers, FiniteSets

CONSTANTS
    MaxRuns,              \* Bound on task runs (1 + resumes/follow_ups)
    MaxGen,               \* Bound on Live generation counter
    MaxSlots,             \* TaskSettings.concurrency semaphore bound (manager.rs)
    MaxPending,           \* Bound on queued pending_messages
    BugAllowCancelRevive  \* TRUE injects a bug allowing a cancelled task to be revived

StatusSet == {"absent", "queued", "running", "completed", "failed", "cancelled", "interrupted"}
ActiveSet == {"queued", "running"}
TerminalSet == {"completed", "failed", "cancelled", "interrupted"}
WorkerPcSet == {"idle", "waiting_slot", "running", "settled"}

VARIABLES
    status,             \* Persisted TaskRecord.status (record.rs)
    runs,               \* Persisted TaskRecord.runs (record.rs)
    live_gen,           \* Current Live.generation in manager.live (0 = absent)
    worker_gen,         \* Generation of the active tokio spawn (0 = none)
    worker_pc,          \* Execution phase of the active launch loop
    slots_used,         \* Acquired Semaphore permits (manager.rs)
    pending,            \* Length of persisted pending_messages (record.rs)
    cancel_req,         \* TRUE when CancelToken / cancelling map is set
    cancelled_revived  \* Ghost: TRUE if cancelled -> queued/running occurred

vars == <<status, runs, live_gen, worker_gen, worker_pc, slots_used,
          pending, cancel_req, cancelled_revived>>

TypeOK ==
    /\ status \in StatusSet
    /\ runs \in 0..MaxRuns
    /\ live_gen \in 0..MaxGen
    /\ worker_gen \in 0..MaxGen
    /\ worker_pc \in WorkerPcSet
    /\ slots_used \in 0..MaxSlots
    /\ pending \in 0..MaxPending
    /\ cancel_req \in BOOLEAN
    /\ cancelled_revived \in BOOLEAN

Init ==
    /\ status = "absent"
    /\ runs = 0
    /\ live_gen = 0
    /\ worker_gen = 0
    /\ worker_pc = "idle"
    /\ slots_used = 0
    /\ pending = 0
    /\ cancel_req = FALSE
    /\ cancelled_revived = FALSE

\* `TaskManager::start()` (manager.rs)
Start ==
    /\ status = "absent"
    /\ live_gen < MaxGen
    /\ runs < MaxRuns
    /\ status' = "queued"
    /\ runs' = 1
    /\ live_gen' = live_gen + 1
    /\ worker_gen' = live_gen + 1
    /\ worker_pc' = "waiting_slot"
    /\ cancel_req' = FALSE
    /\ UNCHANGED <<slots_used, pending, cancelled_revived>>

\* `TaskManager::execute()` acquires semaphore permit and enters Running (manager.rs)
AcquireSlotAndRun ==
    /\ worker_pc = "waiting_slot"
    /\ status = "queued"
    /\ ~cancel_req
    /\ slots_used < MaxSlots
    /\ slots_used' = slots_used + 1
    /\ status' = "running"
    /\ pending' = 0
    /\ worker_pc' = "running"
    /\ UNCHANGED <<runs, live_gen, worker_gen, cancel_req, cancelled_revived>>

\* `TaskManager::execute()` notices cancel while waiting for slot (manager.rs)
CancelWhileWaiting ==
    /\ worker_pc = "waiting_slot"
    /\ cancel_req
    /\ status' = "cancelled"
    /\ pending' = 0
    /\ worker_pc' = "settled"
    /\ UNCHANGED <<runs, live_gen, worker_gen, slots_used, cancel_req, cancelled_revived>>

\* `TaskManager::finish()` after running (manager.rs)
FinishRun ==
    /\ worker_pc = "running"
    /\ \E outcome \in {"completed", "failed"} :
        LET final_status == IF cancel_req THEN "cancelled" ELSE outcome
        IN /\ status' = final_status
           /\ pending' = IF final_status = "cancelled" THEN 0 ELSE pending
           /\ slots_used' = slots_used - 1
           /\ worker_pc' = "settled"
    /\ UNCHANGED <<runs, live_gen, worker_gen, cancel_req, cancelled_revived>>

\* `TaskManager::follow_up()` starts another run if pending messages exist and not cancelled
\* (manager.rs)
FollowUp ==
    /\ worker_pc = "settled"
    /\ status \in {"completed", "failed"}
    /\ ~cancel_req
    /\ pending > 0
    /\ runs < MaxRuns
    /\ status' = "queued"
    /\ runs' = runs + 1
    /\ pending' = 0
    /\ worker_pc' = "waiting_slot"
    /\ UNCHANGED <<live_gen, worker_gen, slots_used, cancel_req, cancelled_revived>>

\* End of `launch()` task: guarded live removal (manager.rs)
SettleAndDropLive ==
    /\ worker_pc = "settled"
    /\ (status = "cancelled" \/ cancel_req \/ pending = 0 \/ runs = MaxRuns)
    /\ live_gen' = IF live_gen = worker_gen THEN 0 ELSE live_gen
    /\ worker_gen' = 0
    /\ worker_pc' = "idle"
    /\ cancel_req' = FALSE
    /\ UNCHANGED <<status, runs, slots_used, pending, cancelled_revived>>

\* `control::send()` queues a pending message while active and not cancelling (control.rs)
SendQueue ==
    /\ status \in ActiveSet
    /\ ~cancel_req
    /\ pending < MaxPending
    /\ pending' = pending + 1
    /\ UNCHANGED <<status, runs, live_gen, worker_gen, worker_pc, slots_used,
                   cancel_req, cancelled_revived>>

\* `control::cancel()` or `TaskManager::cancel()` on a live task (control.rs, manager.rs)
CancelLive ==
    /\ live_gen > 0
    /\ status \in ActiveSet
    /\ ~cancel_req
    /\ cancel_req' = TRUE
    /\ UNCHANGED <<status, runs, live_gen, worker_gen, worker_pc, slots_used,
                   pending, cancelled_revived>>

\* `TaskManager::cancel()` on a non-live active or interrupted task (control.rs, manager.rs)
CancelOrphan ==
    /\ live_gen = 0
    /\ worker_pc = "idle"
    /\ status \in {"queued", "running", "interrupted"}
    /\ status' = "cancelled"
    /\ pending' = 0
    /\ cancel_req' = FALSE
    /\ UNCHANGED <<runs, live_gen, worker_gen, worker_pc, slots_used, cancelled_revived>>

\* `record::reconcile()` marks an unowned active task interrupted (record.rs)
ReconcileOrphan ==
    /\ live_gen = 0
    /\ worker_pc = "idle"
    /\ status \in ActiveSet
    /\ status' = "interrupted"
    /\ UNCHANGED <<runs, live_gen, worker_gen, worker_pc, slots_used,
                   pending, cancel_req, cancelled_revived>>

\* `TaskManager::resume()` revives a finished non-cancelled task (manager.rs, control.rs)
Resume ==
    /\ live_gen = 0
    /\ worker_pc = "idle"
    /\ runs < MaxRuns
    /\ live_gen < MaxGen
    /\ IF BugAllowCancelRevive
       THEN status \in TerminalSet
       ELSE status \in {"completed", "failed", "interrupted"}
    /\ cancelled_revived' = (cancelled_revived \/ status = "cancelled")
    /\ status' = "queued"
    /\ runs' = runs + 1
    /\ live_gen' = 1
    /\ worker_gen' = 1
    /\ worker_pc' = "waiting_slot"
    /\ pending' = 0
    /\ cancel_req' = FALSE
    /\ UNCHANGED <<slots_used>>

\* Explicit terminal stuttering (prevents false deadlock while catching real deadlocks)
Terminated ==
    /\ worker_pc = "idle"
    /\ live_gen = 0
    /\ (status = "cancelled" \/ (status \in TerminalSet /\ runs = MaxRuns))
    /\ UNCHANGED vars

Next ==
    \/ Start
    \/ AcquireSlotAndRun
    \/ CancelWhileWaiting
    \/ FinishRun
    \/ FollowUp
    \/ SettleAndDropLive
    \/ SendQueue
    \/ CancelLive
    \/ CancelOrphan
    \/ ReconcileOrphan
    \/ Resume
    \/ Terminated

\* Weak fairness on worker execution steps so queued/running tasks make progress
Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ WF_vars(AcquireSlotAndRun)
    /\ WF_vars(CancelWhileWaiting)
    /\ WF_vars(FinishRun)
    /\ WF_vars(FollowUp)
    /\ WF_vars(SettleAndDropLive)
    /\ WF_vars(ReconcileOrphan)

\* Safety invariants
InvSlotBounded == slots_used <= MaxSlots
InvRunningHasSlot == (worker_pc = "running") => (slots_used = 1)
InvCancelIsFinal == ~cancelled_revived
InvCancelledHasNoPending == (status = "cancelled") => (pending = 0)
InvRunsPositiveWhenCreated == (status # "absent") => (runs >= 1)
InvLiveMatchesWorker == (worker_gen > 0) => (live_gen = worker_gen)

\* Liveness properties
LivenessQueuedSettles == (status = "queued") ~> (status \in TerminalSet)
LivenessCancelSettles == (cancel_req /\ status \in ActiveSet) ~> (status \in TerminalSet)

=============================================================================
