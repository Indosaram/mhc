---- MODULE IsolationLifecycle ----
(*
 * Formal TLA+ specification for `crates/maho-isolation`.
 *
 * Rust source mapping:
 *   - TaskIsolation::prepare_blocking : crates/maho-isolation/src/lib.rs
 *   - TaskIsolation::finish_blocking  : crates/maho-isolation/src/lib.rs
 *   - lifecycle::prepare              : crates/maho-isolation/src/lifecycle.rs
 *   - lifecycle::retain               : crates/maho-isolation/src/lifecycle.rs
 *   - lifecycle::cleanup              : crates/maho-isolation/src/lifecycle.rs
 *   - lifecycle::finish               : crates/maho-isolation/src/lifecycle.rs
 *   - lifecycle::finish_plain         : crates/maho-isolation/src/lifecycle.rs
 *   - owner::write_owner              : crates/maho-isolation/src/owner.rs
 *   - owner::has_live_owner           : crates/maho-isolation/src/owner.rs
 *   - owner::recently_modified        : crates/maho-isolation/src/owner.rs
 *   - owner::clear_stale              : crates/maho-isolation/src/owner.rs
 *   - Cleanroom spec                  : docs/cleanroom/specs/isolation.md
 *)
EXTENDS Naturals

CONSTANTS
    Pids,              \* {"p1", "p2"}
    Tokens,            \* {"tok1", "tok2"}
    Backends,          \* {"worktree", "copy"}
    BugSweepLiveOwner  \* FALSE in normal model; TRUE in _Neg.cfg to verify non-vacuity

VARIABLES
    phase,                 \* "Idle" | "Creating" | "OwnerWritten" | "Materialized" | "Running" | "Finishing" | "Done"
    dir_exists,            \* Whether deterministic slot `base` (t<digest>) exists on disk
    dir_young,             \* owner.rs recently_modified(&path) (< 600s)
    owner_present,         \* Whether `.mhc-isolation-owner.json` exists in `base`
    owner_pid,             \* Recorded owner pid (owner.rs)
    owner_token,           \* Recorded process start token (owner.rs)
    proc_alive,            \* OS liveness per pid (owner.rs)
    proc_token,            \* OS start token per pid (owner.rs)
    in_live_map,           \* TaskIsolation.live membership (lib.rs)
    backend,               \* Active backend kind
    outcome,               \* "none" | "discarded" | "no_changes" | "applied" | "conflict_plain" | "capture_err" | "prepare_failed" | "swept"
    retained_exists,       \* Whether `<base>.retained-*` exists on disk
    retained_owner_pid,    \* Owner pid recorded in retained dir
    retained_owner_token,  \* Start token recorded in retained dir
    swept_live            \* Ghost: TRUE if clear_stale removed a live or young unmarked dir

vars == <<phase, dir_exists, dir_young, owner_present, owner_pid, owner_token,
          proc_alive, proc_token, in_live_map, backend, outcome,
          retained_exists, retained_owner_pid, retained_owner_token,
          swept_live>>

Phases == {"Idle", "Creating", "OwnerWritten", "Materialized", "Running", "Finishing", "Done"}
Outcomes == {"none", "discarded", "no_changes", "applied", "conflict_plain", "capture_err", "prepare_failed", "swept"}

\* owner.rs has_live_owner (unknown token = alive)
HasLiveOwner(pid, tok) ==
    /\ pid # "none"
    /\ proc_alive[pid]
    /\ (tok = "none" \/ proc_token[pid] = tok)

TypeOK ==
    /\ phase \in Phases
    /\ dir_exists \in BOOLEAN
    /\ dir_young \in BOOLEAN
    /\ owner_present \in BOOLEAN
    /\ owner_pid \in Pids \cup {"none"}
    /\ owner_token \in Tokens \cup {"none"}
    /\ proc_alive \in [Pids -> BOOLEAN]
    /\ proc_token \in [Pids -> Tokens]
    /\ in_live_map \in BOOLEAN
    /\ backend \in Backends \cup {"none"}
    /\ outcome \in Outcomes
    /\ retained_exists \in BOOLEAN
    /\ retained_owner_pid \in Pids \cup {"none"}
    /\ retained_owner_token \in Tokens \cup {"none"}
    /\ swept_live \in BOOLEAN

Init ==
    /\ phase = "Idle"
    /\ dir_exists = FALSE
    /\ dir_young = FALSE
    /\ owner_present = FALSE
    /\ owner_pid = "none"
    /\ owner_token = "none"
    /\ proc_alive = [p \in Pids |-> TRUE]
    /\ proc_token = [p \in Pids |-> "tok1"]
    /\ in_live_map = FALSE
    /\ backend = "none"
    /\ outcome = "none"
    /\ retained_exists = FALSE
    /\ retained_owner_pid = "none"
    /\ retained_owner_token = "none"
    /\ swept_live = FALSE

\* lifecycle.rs create_dir_all(&base)
PrepareCreateDir(p, b) ==
    /\ phase = "Idle"
    /\ proc_alive[p]
    /\ phase' = "Creating"
    /\ dir_exists' = TRUE
    /\ dir_young' = TRUE
    /\ owner_present' = FALSE
    /\ owner_pid' = "none"
    /\ owner_token' = "none"
    /\ backend' = b
    /\ outcome' = "none"
    /\ UNCHANGED <<proc_alive, proc_token, in_live_map,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* lifecycle.rs owner::write_owner(&base, id, &source, requested.as_str())
PrepareWriteOwner(p, record_tok) ==
    /\ phase = "Creating"
    /\ proc_alive[p]
    /\ dir_exists
    /\ phase' = "OwnerWritten"
    /\ owner_present' = TRUE
    /\ owner_pid' = p
    /\ owner_token' = IF record_tok THEN proc_token[p] ELSE "none"
    /\ UNCHANGED <<dir_exists, dir_young, proc_alive, proc_token, in_live_map,
                   backend, outcome, retained_exists, retained_owner_pid,
                   retained_owner_token, swept_live>>

\* lifecycle.rs backend start + baseline snapshot; lib.rs live.insert(handle, prepared)
PrepareMaterialize ==
    /\ phase = "OwnerWritten"
    /\ owner_present
    /\ HasLiveOwner(owner_pid, owner_token)
    /\ phase' = "Materialized"
    /\ in_live_map' = TRUE
    /\ UNCHANGED <<dir_exists, dir_young, owner_present, owner_pid, owner_token,
                   proc_alive, proc_token, backend, outcome,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* lifecycle.rs rollback on prepare error (stop + remove_existing(&base))
PrepareFailRollback ==
    /\ phase \in {"Creating", "OwnerWritten"}
    /\ phase' = "Done"
    /\ dir_exists' = FALSE
    /\ dir_young' = FALSE
    /\ owner_present' = FALSE
    /\ owner_pid' = "none"
    /\ owner_token' = "none"
    /\ in_live_map' = FALSE
    /\ outcome' = "prepare_failed"
    /\ UNCHANGED <<proc_alive, proc_token, backend,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* Child starts running inside prepared workspace
StartChild ==
    /\ phase = "Materialized"
    /\ HasLiveOwner(owner_pid, owner_token)
    /\ phase' = "Running"
    /\ UNCHANGED <<dir_exists, dir_young, owner_present, owner_pid, owner_token,
                   proc_alive, proc_token, in_live_map, backend, outcome,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* lib.rs finish_blocking removes handle from live map and enters lifecycle::finish
BeginFinish ==
    /\ phase = "Running"
    /\ in_live_map
    /\ HasLiveOwner(owner_pid, owner_token)
    /\ phase' = "Finishing"
    /\ in_live_map' = FALSE
    /\ UNCHANGED <<dir_exists, dir_young, owner_present, owner_pid, owner_token,
                   proc_alive, proc_token, backend, outcome,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* lifecycle.rs !succeeded => cleanup(prepared)
FinishDiscard ==
    /\ phase = "Finishing"
    /\ phase' = "Done"
    /\ dir_exists' = FALSE
    /\ dir_young' = FALSE
    /\ owner_present' = FALSE
    /\ owner_pid' = "none"
    /\ owner_token' = "none"
    /\ outcome' = "discarded"
    /\ UNCHANGED <<proc_alive, proc_token, in_live_map, backend,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* lifecycle.rs succeeded, keep = FALSE => cleanup(prepared)
FinishCleanup(out) ==
    /\ phase = "Finishing"
    /\ out \in {"no_changes", "applied"}
    /\ phase' = "Done"
    /\ dir_exists' = FALSE
    /\ dir_young' = FALSE
    /\ owner_present' = FALSE
    /\ owner_pid' = "none"
    /\ owner_token' = "none"
    /\ outcome' = out
    /\ UNCHANGED <<proc_alive, proc_token, in_live_map, backend,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* lifecycle.rs retain(prepared) moves merged + OWNER_FILE to *.retained-* and removes base
FinishRetain(out) ==
    /\ phase = "Finishing"
    /\ out \in {"conflict_plain", "capture_err"}
    /\ phase' = "Done"
    /\ dir_exists' = FALSE
    /\ dir_young' = FALSE
    /\ owner_present' = FALSE
    /\ owner_pid' = "none"
    /\ owner_token' = "none"
    /\ outcome' = out
    /\ retained_exists' = TRUE
    /\ retained_owner_pid' = owner_pid
    /\ retained_owner_token' = owner_token
    /\ UNCHANGED <<proc_alive, proc_token, in_live_map, backend, swept_live>>

\* Directory ages past 600s threshold (owner.rs)
AgeDirectory ==
    /\ dir_exists
    /\ dir_young
    /\ dir_young' = FALSE
    /\ UNCHANGED <<phase, dir_exists, owner_present, owner_pid, owner_token,
                   proc_alive, proc_token, in_live_map, backend, outcome,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* Owner process exits (crash or normal exit)
ProcessExit(p) ==
    /\ proc_alive[p]
    /\ proc_alive' = [proc_alive EXCEPT ![p] = FALSE]
    /\ UNCHANGED <<phase, dir_exists, dir_young, owner_present, owner_pid, owner_token,
                   proc_token, in_live_map, backend, outcome,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* OS recycles a dead pid with a new start token (owner.rs)
ProcessRecycle(p, tok) ==
    /\ ~proc_alive[p]
    /\ tok # proc_token[p]
    /\ proc_alive' = [proc_alive EXCEPT ![p] = TRUE]
    /\ proc_token' = [proc_token EXCEPT ![p] = tok]
    /\ UNCHANGED <<phase, dir_exists, dir_young, owner_present, owner_pid, owner_token,
                   in_live_map, backend, outcome,
                   retained_exists, retained_owner_pid, retained_owner_token,
                   swept_live>>

\* owner.rs clear_stale sweeping deterministic slot `base`
ClearStaleBase ==
    /\ dir_exists
    /\ LET is_live == owner_present /\ HasLiveOwner(owner_pid, owner_token)
           is_fresh_unmarked == (~owner_present) /\ dir_young
       IN
       IF BugSweepLiveOwner THEN
           /\ is_live
           /\ swept_live' = TRUE
           /\ dir_exists' = FALSE
           /\ dir_young' = FALSE
           /\ owner_present' = FALSE
           /\ owner_pid' = "none"
           /\ owner_token' = "none"
           /\ in_live_map' = FALSE
           /\ phase' = "Done"
           /\ outcome' = "swept"
           /\ UNCHANGED <<proc_alive, proc_token, backend,
                          retained_exists, retained_owner_pid, retained_owner_token>>
       ELSE
           /\ ~is_live
           /\ ~is_fresh_unmarked
           /\ swept_live' = swept_live
           /\ dir_exists' = FALSE
           /\ dir_young' = FALSE
           /\ owner_present' = FALSE
           /\ owner_pid' = "none"
           /\ owner_token' = "none"
           /\ in_live_map' = FALSE
           /\ phase' = "Done"
           /\ outcome' = "swept"
           /\ UNCHANGED <<proc_alive, proc_token, backend,
                          retained_exists, retained_owner_pid, retained_owner_token>>

\* owner.rs clear_stale sweeping *.retained-* when include_retained = TRUE
ClearStaleRetained(include_retained) ==
    /\ retained_exists
    /\ include_retained
    /\ ~HasLiveOwner(retained_owner_pid, retained_owner_token)
    /\ retained_exists' = FALSE
    /\ retained_owner_pid' = "none"
    /\ retained_owner_token' = "none"
    /\ UNCHANGED <<phase, dir_exists, dir_young, owner_present, owner_pid, owner_token,
                   proc_alive, proc_token, in_live_map, backend, outcome,
                   swept_live>>

Next ==
    \/ \E p \in Pids, b \in Backends: PrepareCreateDir(p, b)
    \/ \E p \in Pids, r \in BOOLEAN: PrepareWriteOwner(p, r)
    \/ PrepareMaterialize
    \/ PrepareFailRollback
    \/ StartChild
    \/ BeginFinish
    \/ FinishDiscard
    \/ \E o \in {"no_changes", "applied"}: FinishCleanup(o)
    \/ \E o \in {"conflict_plain", "capture_err"}: FinishRetain(o)
    \/ AgeDirectory
    \/ \E p \in Pids: ProcessExit(p)
    \/ \E p \in Pids, t \in Tokens: ProcessRecycle(p, t)
    \/ ClearStaleBase
    \/ \E inc \in BOOLEAN: ClearStaleRetained(inc)

Fairness ==
    /\ WF_vars(PrepareMaterialize)
    /\ WF_vars(StartChild)
    /\ WF_vars(BeginFinish)
    /\ WF_vars(FinishDiscard)
    /\ WF_vars(ClearStaleBase)
    /\ \A p \in Pids, r \in BOOLEAN: WF_vars(PrepareWriteOwner(p, r))
    /\ WF_vars(AgeDirectory)

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety invariants
InvNeverSweepLiveOrFresh == ~swept_live

InvFinishConsumesLiveHandle ==
    phase = "Done" => ~in_live_map

InvNoBaseAndRetainedConflict ==
    (phase = "Done" /\ outcome \in {"conflict_plain", "capture_err"}) => ~dir_exists

InvFailureDiscardsBase ==
    (phase = "Done" /\ outcome = "discarded") => (~dir_exists /\ ~owner_present /\ ~in_live_map)

InvOwnerExistsBeforeMaterialize ==
    phase \in {"OwnerWritten", "Materialized", "Running", "Finishing"} =>
        (dir_exists /\ owner_present)


\* Liveness: any running isolated task with a live owner eventually finishes cleanly
LivenessFinishingEventuallyDone ==
    (phase = "Finishing") ~> (phase = "Done")

====
