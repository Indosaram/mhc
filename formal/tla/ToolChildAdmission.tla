---- MODULE ToolChildAdmission ----
(*
 * Formal TLA+ specification for `crates/maho-tool-child`.
 *
 * Rust source mapping:
 *   - host_call_capacity / HostCallAdmission::{submit, settle} : crates/maho-tool-child/src/admission.rs
 *   - JobAdmission::{admit, finish}                            : crates/maho-tool-child/src/admission.rs
 *   - WakeState::{fits, admit} / WakeAdmission::{send, ack}    : crates/maho-tool-child/src/flow_control.rs
 *   - BarrierClock::{record_ack, record_invoke}                : crates/maho-tool-child/src/barrier_clock.rs
 *   - proof_is_ordered                                         : crates/maho-tool-child/src/barrier_clock.rs
 *   - contain_child / ChildContainment::kill                   : crates/maho-tool-child/src/child_containment.rs
 *   - TOOL_CHILD_LIMITS                                        : crates/maho-tool-child/src/protocol.rs
 *)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    CallIds,                    \* Finite set of host call IDs, e.g. {"c1", "c2", "c3"}
    MaxHostActive,              \* Scaled TOOL_CHILD_LIMITS.host_call_active (8 in prod)
    MaxHostWaiting,             \* Scaled TOOL_CHILD_LIMITS.host_call_waiting (256 in prod)
    OrdJobIds,                  \* Finite set of ordinary job IDs, e.g. {"j1"}
    MaxOrdinaryJobs,            \* Scaled TOOL_CHILD_LIMITS.jobs (32 in prod)
    NestedJobIds,               \* Finite set of nested job IDs, e.g. {"n1", "n2"}
    WakeIds,                    \* Finite set of wake IDs, e.g. {"w1", "w2"}
    MaxWakePending,             \* Scaled TOOL_CHILD_LIMITS.wake_pending (64 in prod)
    MaxWakeBytes,               \* Scaled TOOL_CHILD_LIMITS.wake_pending_bytes (1 MiB in prod)
    MaxClock,                   \* Bounded monotonic barrier clock horizon for TLC
    BugAllowDuplicateWakeBytes  \* FALSE in normal model; TRUE lets a wake id repeat while pending

VARIABLES
    \* HostCallAdmission (admission.rs)
    hc_active,                  \* SUBSET CallIds
    hc_waiting,                 \* Seq(CallIds): FIFO waiting queue
    \* JobAdmission (admission.rs)
    ordinary_jobs,              \* SUBSET OrdJobIds
    nested_jobs,                \* SUBSET NestedJobIds
    \* WakeAdmission (flow_control.rs)
    wake_pending,               \* [WakeIds -> 0..MaxWakeBytes] (0 = absent, >0 = bytes)
    wake_bytes,                 \* 0..(2 * MaxWakeBytes): WakeState.pending_bytes
    wake_blocked,               \* Seq([id: WakeIds, bytes: 1..MaxWakeBytes])
    \* Child containment & barrier clock (child_containment.rs, barrier_clock.rs)
    child_state,                \* {"unspawned", "contained", "acked", "invoked", "killed"}
    clock,                      \* 0..MaxClock
    ack_tick,                   \* 0..MaxClock (0 = not yet)
    invoke_tick                 \* 0..MaxClock (0 = not yet)

vars == <<
    hc_active, hc_waiting,
    ordinary_jobs, nested_jobs,
    wake_pending, wake_bytes, wake_blocked,
    child_state, clock, ack_tick, invoke_tick
>>

HostCallCap == MaxHostActive + MaxHostWaiting

SeqRange(s) == { s[i] : i \in 1..Len(s) }

NoDupSeq(s) == \A i, j \in 1..Len(s) : (i /= j) => (s[i] /= s[j])

PendingCount == Cardinality({ w \in WakeIds : wake_pending[w] > 0 })

RECURSIVE SumPending(_)
SumPending(S) ==
    IF S = {} THEN 0
    ELSE LET w == CHOOSE x \in S : TRUE
         IN wake_pending[w] + SumPending(S \ {w})

WakeFits(b) ==
    /\ PendingCount < MaxWakePending
    /\ wake_bytes + b <= MaxWakeBytes

\* Remove element at index idx from sequence s
RemoveAt(s, idx) ==
    SubSeq(s, 1, idx - 1) \o SubSeq(s, idx + 1, Len(s))

\* Drain FIFO head of wake_blocked while it fits (flow_control.rs)
RECURSIVE DrainBlocked(_, _, _)
DrainBlocked(pend, bytes, blk) ==
    IF Len(blk) = 0 THEN [p |-> pend, b |-> bytes, q |-> blk]
    ELSE LET next == Head(blk)
             cnt  == Cardinality({ w \in WakeIds : pend[w] > 0 })
         IN IF cnt < MaxWakePending /\ bytes + next.bytes <= MaxWakeBytes
            THEN DrainBlocked(
                     [pend EXCEPT ![next.id] = next.bytes],
                     bytes + next.bytes,
                     Tail(blk))
            ELSE [p |-> pend, b |-> bytes, q |-> blk]

BlockedRecord == [id: WakeIds, bytes: 1..MaxWakeBytes]

TypeOK ==
    /\ hc_active \subseteq CallIds
    /\ hc_waiting \in Seq(CallIds)
    /\ Len(hc_waiting) <= MaxHostWaiting
    /\ ordinary_jobs \subseteq OrdJobIds
    /\ nested_jobs \subseteq NestedJobIds
    /\ wake_pending \in [WakeIds -> 0..MaxWakeBytes]
    /\ wake_bytes \in 0..(2 * MaxWakeBytes)
    /\ wake_blocked \in Seq(BlockedRecord)
    /\ Len(wake_blocked) <= 2
    /\ child_state \in {"unspawned", "contained", "acked", "invoked", "killed"}
    /\ clock \in 0..MaxClock
    /\ ack_tick \in 0..MaxClock
    /\ invoke_tick \in 0..MaxClock

Init ==
    /\ hc_active = {}
    /\ hc_waiting = <<>>
    /\ ordinary_jobs = {}
    /\ nested_jobs = {}
    /\ wake_pending = [w \in WakeIds |-> 0]
    /\ wake_bytes = 0
    /\ wake_blocked = <<>>
    /\ child_state = "unspawned"
    /\ clock = 0
    /\ ack_tick = 0
    /\ invoke_tick = 0

\* ==================== HostCallAdmission (admission.rs) ====================

SubmitHostCall(c) ==
    /\ c \notin hc_active
    /\ c \notin SeqRange(hc_waiting)
    /\ IF Cardinality(hc_active) < MaxHostActive /\ Len(hc_waiting) = 0
       THEN /\ hc_active' = hc_active \cup {c}
            /\ hc_waiting' = hc_waiting
       ELSE /\ Cardinality(hc_active) + Len(hc_waiting) < HostCallCap
            /\ hc_active' = hc_active
            /\ hc_waiting' = Append(hc_waiting, c)
    /\ UNCHANGED <<ordinary_jobs, nested_jobs, wake_pending, wake_bytes, wake_blocked,
                   child_state, clock, ack_tick, invoke_tick>>

SettleActiveHostCall(c) ==
    /\ c \in hc_active
    /\ IF Len(hc_waiting) > 0
       THEN /\ hc_active' = (hc_active \ {c}) \cup {Head(hc_waiting)}
            /\ hc_waiting' = Tail(hc_waiting)
       ELSE /\ hc_active' = hc_active \ {c}
            /\ hc_waiting' = hc_waiting
    /\ UNCHANGED <<ordinary_jobs, nested_jobs, wake_pending, wake_bytes, wake_blocked,
                   child_state, clock, ack_tick, invoke_tick>>

WithdrawWaitingHostCall(c) ==
    /\ c \in SeqRange(hc_waiting)
    /\ \E idx \in 1..Len(hc_waiting) :
        /\ hc_waiting[idx] = c
        /\ hc_waiting' = RemoveAt(hc_waiting, idx)
    /\ UNCHANGED <<hc_active, ordinary_jobs, nested_jobs, wake_pending, wake_bytes, wake_blocked,
                   child_state, clock, ack_tick, invoke_tick>>

\* ==================== JobAdmission (admission.rs) ====================

AdmitOrdinaryJob(j) ==
    /\ j \notin ordinary_jobs
    /\ Cardinality(ordinary_jobs) < MaxOrdinaryJobs
    /\ ordinary_jobs' = ordinary_jobs \cup {j}
    /\ UNCHANGED <<hc_active, hc_waiting, nested_jobs, wake_pending, wake_bytes, wake_blocked,
                   child_state, clock, ack_tick, invoke_tick>>

AdmitNestedJob(n) ==
    /\ n \notin nested_jobs
    /\ (ordinary_jobs /= {} \/ nested_jobs /= {})
    /\ Cardinality(nested_jobs) < HostCallCap
    /\ nested_jobs' = nested_jobs \cup {n}
    /\ UNCHANGED <<hc_active, hc_waiting, ordinary_jobs, wake_pending, wake_bytes, wake_blocked,
                   child_state, clock, ack_tick, invoke_tick>>

FinishOrdinaryJob(j) ==
    /\ j \in ordinary_jobs
    /\ ordinary_jobs' = ordinary_jobs \ {j}
    /\ UNCHANGED <<hc_active, hc_waiting, nested_jobs, wake_pending, wake_bytes, wake_blocked,
                   child_state, clock, ack_tick, invoke_tick>>

FinishNestedJob(n) ==
    /\ n \in nested_jobs
    /\ nested_jobs' = nested_jobs \ {n}
    /\ UNCHANGED <<hc_active, hc_waiting, ordinary_jobs, wake_pending, wake_bytes, wake_blocked,
                   child_state, clock, ack_tick, invoke_tick>>

\* ==================== WakeAdmission (flow_control.rs) ====================

BlockedIds == { wake_blocked[i].id : i \in 1..Len(wake_blocked) }

SendWake(w, b) ==
    /\ b \in 1..MaxWakeBytes
    /\ IF BugAllowDuplicateWakeBytes
       THEN TRUE
       ELSE (wake_pending[w] = 0 /\ w \notin BlockedIds)
    /\ IF Len(wake_blocked) = 0 /\ WakeFits(b)
       THEN /\ wake_bytes + b <= 2 * MaxWakeBytes
            /\ wake_pending' = [wake_pending EXCEPT ![w] = b]
            /\ wake_bytes' = wake_bytes + b
            /\ wake_blocked' = wake_blocked
       ELSE /\ Len(wake_blocked) < 2
            /\ wake_pending' = wake_pending
            /\ wake_bytes' = wake_bytes
            /\ wake_blocked' = Append(wake_blocked, [id |-> w, bytes |-> b])
    /\ UNCHANGED <<hc_active, hc_waiting, ordinary_jobs, nested_jobs,
                   child_state, clock, ack_tick, invoke_tick>>

AckWake(w) ==
    /\ wake_pending[w] > 0
    /\ LET freed == wake_pending[w]
           base_p == [wake_pending EXCEPT ![w] = 0]
           base_b == wake_bytes - freed
           res == DrainBlocked(base_p, base_b, wake_blocked)
       IN /\ wake_pending' = res.p
          /\ wake_bytes' = res.b
          /\ wake_blocked' = res.q
    /\ UNCHANGED <<hc_active, hc_waiting, ordinary_jobs, nested_jobs,
                   child_state, clock, ack_tick, invoke_tick>>

\* ==================== Containment & BarrierClock (child_containment.rs, barrier_clock.rs) ====================

ContainChild ==
    /\ child_state = "unspawned"
    /\ child_state' = "contained"
    /\ UNCHANGED <<hc_active, hc_waiting, ordinary_jobs, nested_jobs,
                   wake_pending, wake_bytes, wake_blocked,
                   clock, ack_tick, invoke_tick>>

RecordAck ==
    /\ child_state = "contained"
    /\ clock < MaxClock
    /\ clock' = clock + 1
    /\ ack_tick' = clock + 1
    /\ child_state' = "acked"
    /\ UNCHANGED <<hc_active, hc_waiting, ordinary_jobs, nested_jobs,
                   wake_pending, wake_bytes, wake_blocked, invoke_tick>>

RecordInvoke ==
    /\ child_state = "acked"
    /\ clock < MaxClock
    /\ clock' = clock + 1
    /\ invoke_tick' = clock + 1
    /\ child_state' = "invoked"
    /\ UNCHANGED <<hc_active, hc_waiting, ordinary_jobs, nested_jobs,
                   wake_pending, wake_bytes, wake_blocked, ack_tick>>

KillChild ==
    /\ child_state \in {"contained", "acked", "invoked"}
    /\ child_state' = "killed"
    /\ UNCHANGED <<hc_active, hc_waiting, ordinary_jobs, nested_jobs,
                   wake_pending, wake_bytes, wake_blocked,
                   clock, ack_tick, invoke_tick>>

Next ==
    \/ \E c \in CallIds : SubmitHostCall(c)
    \/ \E c \in CallIds : SettleActiveHostCall(c)
    \/ \E c \in CallIds : WithdrawWaitingHostCall(c)
    \/ \E j \in OrdJobIds : AdmitOrdinaryJob(j)
    \/ \E n \in NestedJobIds : AdmitNestedJob(n)
    \/ \E j \in OrdJobIds : FinishOrdinaryJob(j)
    \/ \E n \in NestedJobIds : FinishNestedJob(n)
    \/ \E w \in WakeIds, b \in 1..MaxWakeBytes : SendWake(w, b)
    \/ \E w \in WakeIds : AckWake(w)
    \/ ContainChild
    \/ RecordAck
    \/ RecordInvoke
    \/ KillChild

Fairness ==
    /\ \A c \in CallIds : WF_vars(SettleActiveHostCall(c))
    /\ \A w \in WakeIds : WF_vars(AckWake(w))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ======================== SAFETY INVARIANTS ========================

InvHostCallCap ==
    /\ Cardinality(hc_active) <= MaxHostActive
    /\ Cardinality(hc_active) + Len(hc_waiting) <= HostCallCap

InvHostCallNoGap ==
    Len(hc_waiting) > 0 => Cardinality(hc_active) = MaxHostActive

InvHostCallDisjoint ==
    /\ hc_active \cap SeqRange(hc_waiting) = {}
    /\ NoDupSeq(hc_waiting)

InvJobBounds ==
    /\ Cardinality(ordinary_jobs) <= MaxOrdinaryJobs
    /\ Cardinality(nested_jobs) <= HostCallCap

InvWakeBounds ==
    /\ PendingCount <= MaxWakePending
    /\ wake_bytes <= MaxWakeBytes

\* Directly catches flow_control.rs where duplicate wake_id leaks pending_bytes
InvWakeBytesExact ==
    wake_bytes = SumPending(WakeIds)

\* Causal barrier proof (barrier_clock.rs)
InvContainmentBeforeInvoke ==
    child_state = "invoked" => (ack_tick > 0 /\ ack_tick < invoke_tick)

\* ======================== LIVENESS PROPERTIES ========================

LivenessHostCallNoStarvation ==
    \A c \in CallIds : [](c \in SeqRange(hc_waiting) => <>(c \notin SeqRange(hc_waiting)))

LivenessWakeAcked ==
    \A w \in WakeIds : [](wake_pending[w] > 0 => <>(wake_pending[w] = 0))

====
