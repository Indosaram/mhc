-------------------------- MODULE TeamCoordination --------------------------
\* Formal model of team member coordination, notice-retry staleness filtering,
\* and team tasklist dependency/ownership transitions in `crates/maho-team/src/`.
\*
\* Source mapping (exact file:line references):
\* - `crates/maho-team/src/team.rs`      TeamStatus enum & is_final()
\* - `crates/maho-team/src/team.rs`    MemberState enum
\* - `crates/maho-team/src/team.rs`    TeamNoticeGeneration::stale_reason()
\* - `crates/maho-team/src/team.rs`    start_pending() respects max_parallel
\* - `crates/maho-team/src/team.rs`    step() timeout / settle / queue delivery
\* - `crates/maho-team/src/team.rs`    attempt_delivery() retry & stale drop
\* - `crates/maho-team/src/tasklist.rs`  ItemStatus enum
\* - `crates/maho-team/src/tasklist.rs` DirLock::acquire(), an OS file lock (not modelled)
\* - `crates/maho-team/src/tasklist.rs` open_blockers()
\* - `crates/maho-team/src/tasklist.rs` update() & claim()
\*
\* By spec (docs/cleanroom/specs/task-control.md §4): a blocker that still exists must be
\* `completed`, so a `deleted` one keeps blocking; and anyone may delete an item.

EXTENDS Integers, FiniteSets

CONSTANTS
    Members,            \* Set of member names (e.g., {"m1", "m2"})
    Items,              \* Set of tasklist items (e.g., {"i1", "i2"} where i2 blocked by i1)
    MaxParallel,        \* TeamLimits.max_parallel (team.rs)
    MaxRuns,            \* Bound on per-member run count
    MaxRetries,         \* Bound modeling NOTICE_RETRIES (team.rs)
    BugSkipStaleCheck   \* TRUE bypasses TeamNoticeGeneration::stale_reason (team.rs)

None == "none"
TeamStatuses == {"running", "settled", "stopped", "timed_out"}
MemberStates == {"pending", "active", "idle", "stopped"}
ItemStatuses == {"pending", "claimed", "in_progress", "completed", "deleted"}

VARIABLES
    team_status,            \* TeamFile.status (team.rs)
    member_state,           \* [Members -> MemberStates] (team.rs)
    member_runs,            \* [Members -> 0..MaxRuns]
    collected,              \* Inner.collected (team.rs)
    notice_pending,         \* TRUE if a held update is waiting in retry queue (team.rs)
    notice_gen_runs,        \* Snapshot TeamNoticeGeneration.runs (team.rs)
    notice_gen_collected,   \* Snapshot TeamNoticeGeneration.collected (team.rs)
    notice_tries,           \* Retry attempt counter (team.rs)
    stale_notice_delivered, \* Ghost: TRUE if a stale notice was delivered instead of dropped
    blocker_violated,       \* Ghost: TRUE if i2 was claimed while i1 # completed
    task_status,            \* [Items -> ItemStatuses] (tasklist.rs)
    task_owner              \* [Items -> Members \cup {None}] (tasklist.rs)

vars == <<team_status, member_state, member_runs, collected,
          notice_pending, notice_gen_runs, notice_gen_collected,
          notice_tries, stale_notice_delivered, blocker_violated, task_status, task_owner>>

ActiveMembers == {m \in Members : member_state[m] = "active"}

NoticeIsStale ==
    \/ (collected /\ ~notice_gen_collected)
    \/ \E m \in Members : member_runs[m] > notice_gen_runs[m]

TypeOK ==
    /\ team_status \in TeamStatuses
    /\ member_state \in [Members -> MemberStates]
    /\ member_runs \in [Members -> 0..MaxRuns]
    /\ collected \in BOOLEAN
    /\ notice_pending \in BOOLEAN
    /\ notice_gen_runs \in [Members -> 0..MaxRuns]
    /\ notice_gen_collected \in BOOLEAN
    /\ notice_tries \in 0..MaxRetries
    /\ stale_notice_delivered \in BOOLEAN
    /\ blocker_violated \in BOOLEAN
    /\ task_status \in [Items -> ItemStatuses]
    /\ task_owner \in [Items -> Members \cup {None}]

Init ==
    /\ team_status = "running"
    /\ member_state = [m \in Members |-> "pending"]
    /\ member_runs = [m \in Members |-> 0]
    /\ collected = FALSE
    /\ notice_pending = FALSE
    /\ notice_gen_runs = [m \in Members |-> 0]
    /\ notice_gen_collected = FALSE
    /\ notice_tries = 0
    /\ stale_notice_delivered = FALSE
    /\ blocker_violated = FALSE
    /\ task_status = [i \in Items |-> "pending"]
    /\ task_owner = [i \in Items |-> None]

\* `Team::start_pending()` starts a pending member while under max_parallel (team.rs)
StartMember(m) ==
    /\ team_status = "running"
    /\ member_state[m] = "pending"
    /\ member_runs[m] < MaxRuns
    /\ Cardinality(ActiveMembers) < MaxParallel
    /\ member_state' = [member_state EXCEPT ![m] = "active"]
    /\ member_runs' = [member_runs EXCEPT ![m] = @ + 1]
    /\ UNCHANGED <<team_status, collected, notice_pending, notice_gen_runs,
                   notice_gen_collected, notice_tries, stale_notice_delivered,
                   blocker_violated, task_status, task_owner>>

\* Active member finishes its run and may enqueue a retryable update (team.rs)
FinishMember(m) ==
    /\ team_status = "running"
    /\ member_state[m] = "active"
    /\ member_state' = [member_state EXCEPT ![m] = "idle"]
    /\ IF ~notice_pending
       THEN /\ notice_pending' = TRUE
            /\ notice_gen_runs' = member_runs
            /\ notice_gen_collected' = collected
            /\ notice_tries' = 0
       ELSE UNCHANGED <<notice_pending, notice_gen_runs, notice_gen_collected, notice_tries>>
    /\ UNCHANGED <<team_status, member_runs, collected, stale_notice_delivered,
                   blocker_violated, task_status, task_owner>>

\* `Team::step()` transitions to Settled once all members are idle or stopped (team.rs)
SettleTeam ==
    /\ team_status = "running"
    /\ \A m \in Members : member_state[m] \in {"idle", "stopped"}
    /\ team_status' = "settled"
    /\ UNCHANGED <<member_state, member_runs, collected, notice_pending, notice_gen_runs,
                   notice_gen_collected, notice_tries, stale_notice_delivered,
                   blocker_violated, task_status, task_owner>>

\* `team_wait` collects results (team.rs)
CollectResults ==
    /\ team_status \in {"running", "settled"}
    /\ ~collected
    /\ collected' = TRUE
    /\ UNCHANGED <<team_status, member_state, member_runs, notice_pending, notice_gen_runs,
                   notice_gen_collected, notice_tries, stale_notice_delivered,
                   blocker_violated, task_status, task_owner>>

\* `Team::step()` wall-clock timeout or stop stops all members (team.rs)
StopOrTimeoutTeam(final_st) ==
    /\ final_st \in {"stopped", "timed_out"}
    /\ team_status \in {"running", "settled"}
    /\ team_status' = final_st
    /\ member_state' = [m \in Members |->
                            IF member_state[m] \in {"pending", "active"}
                            THEN "stopped"
                            ELSE member_state[m]]
    /\ UNCHANGED <<member_runs, collected, notice_pending, notice_gen_runs,
                   notice_gen_collected, notice_tries, stale_notice_delivered,
                   blocker_violated, task_status, task_owner>>

\* `Team::attempt_delivery()` checks staleness, delivers, or retries up to MaxRetries (team.rs)
AttemptDelivery ==
    /\ notice_pending
    /\ IF ~BugSkipStaleCheck /\ NoticeIsStale
       THEN /\ notice_pending' = FALSE
            /\ notice_tries' = 0
            /\ stale_notice_delivered' = stale_notice_delivered
       ELSE \/ /\ notice_pending' = FALSE
               /\ notice_tries' = 0
               /\ stale_notice_delivered' = (stale_notice_delivered \/ NoticeIsStale)
            \/ /\ notice_tries < MaxRetries
               /\ notice_tries' = notice_tries + 1
               /\ notice_pending' = TRUE
               /\ stale_notice_delivered' = stale_notice_delivered
            \/ /\ notice_tries = MaxRetries
               /\ notice_pending' = FALSE
               /\ notice_tries' = 0
               /\ stale_notice_delivered' = stale_notice_delivered
    /\ UNCHANGED <<team_status, member_state, member_runs, collected,
                   notice_gen_runs, notice_gen_collected, blocker_violated, task_status, task_owner>>

\* `Tasklist::claim()` for item i by member m (tasklist.rs)
\* Item "i2" is blocked by "i1" (tasklist.rs)
ClaimTask(i, m) ==
    /\ task_status[i] = "pending"
    /\ (i = "i2" => task_status["i1"] = "completed")
    /\ task_status' = [task_status EXCEPT ![i] = "claimed"]
    /\ task_owner' = [task_owner EXCEPT ![i] = m]
    /\ blocker_violated' = (blocker_violated \/ (i = "i2" /\ task_status["i1"] # "completed"))
    /\ UNCHANGED <<team_status, member_state, member_runs, collected,
                   notice_pending, notice_gen_runs, notice_gen_collected,
                   notice_tries, stale_notice_delivered>>

\* `Tasklist::update()` transitions Claimed -> InProgress -> Completed by owner (tasklist.rs)
StartTask(i, m) ==
    /\ task_status[i] = "claimed"
    /\ task_owner[i] = m
    /\ task_status' = [task_status EXCEPT ![i] = "in_progress"]
    /\ UNCHANGED <<team_status, member_state, member_runs, collected,
                   notice_pending, notice_gen_runs, notice_gen_collected,
                   notice_tries, stale_notice_delivered, blocker_violated, task_owner>>

CompleteTask(i, m) ==
    /\ task_status[i] = "in_progress"
    /\ task_owner[i] = m
    /\ task_status' = [task_status EXCEPT ![i] = "completed"]
    /\ UNCHANGED <<team_status, member_state, member_runs, collected,
                   notice_pending, notice_gen_runs, notice_gen_collected,
                   notice_tries, stale_notice_delivered, blocker_violated, task_owner>>

\* `Tasklist::update(..., Deleted)` has no owner check (tasklist.rs)
DeleteTask(i) ==
    /\ task_status[i] # "deleted"
    /\ task_status' = [task_status EXCEPT ![i] = "deleted"]
    /\ UNCHANGED <<team_status, member_state, member_runs, collected,
                   notice_pending, notice_gen_runs, notice_gen_collected,
                   notice_tries, stale_notice_delivered, blocker_violated, task_owner>>

\* Explicit terminal stuttering (prevents false deadlock while catching real deadlocks)
Terminated ==
    /\ team_status \in {"stopped", "timed_out"}
    /\ ~notice_pending
    /\ \A i \in Items : task_status[i] \in {"completed", "deleted"}
    /\ UNCHANGED vars

Next ==
    \/ \E m \in Members : StartMember(m)
    \/ \E m \in Members : FinishMember(m)
    \/ SettleTeam
    \/ CollectResults
    \/ \E s \in {"stopped", "timed_out"} : StopOrTimeoutTeam(s)
    \/ AttemptDelivery
    \/ \E i \in Items, m \in Members : ClaimTask(i, m)
    \/ \E i \in Items, m \in Members : StartTask(i, m)
    \/ \E i \in Items, m \in Members : CompleteTask(i, m)
    \/ \E i \in Items : DeleteTask(i)
    \/ Terminated

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ \A m \in Members : WF_vars(StartMember(m))
    /\ \A m \in Members : WF_vars(FinishMember(m))
    /\ WF_vars(SettleTeam)
    /\ WF_vars(AttemptDelivery)

\* Safety invariants
InvParallelBounded == Cardinality(ActiveMembers) <= MaxParallel
InvFinalTeamNoActive ==
    (team_status \in {"stopped", "timed_out"}) => (ActiveMembers = {})
InvNoStaleNoticeDelivered == ~stale_notice_delivered
InvClaimedHasOwner ==
    \A i \in Items :
        (task_status[i] \in {"claimed", "in_progress", "completed"}) => (task_owner[i] # None)
InvPendingHasNoOwner ==
    \A i \in Items :
        (task_status[i] = "pending") => (task_owner[i] = None)
InvBlockedNotClaimed == ~blocker_violated
InvNoticeTriesBounded == notice_tries <= MaxRetries

\* Liveness properties
LivenessTeamSettles == <>(team_status \in {"settled", "stopped", "timed_out"})
LivenessNoticeDrains == notice_pending ~> ~notice_pending

=============================================================================
