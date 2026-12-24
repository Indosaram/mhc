-------------------------- MODULE MemoryStore --------------------------
(*
 * Formal model of the file-backed exclusive lock acquisition, stale-owner
 * reclamation, and nonce-checked release protocol in:
 *   - crates/maho-memory/src/lock_acquire.rs
 *   - crates/maho-memory/src/stale_holder.rs
 *
 * Rust source mapping:
 *   - lock_acquire.rs    Freshness { Alive, ProvenDead, Unknown }
 *   - lock_acquire.rs   freshness(owner, holder, liveness, local, lock_age)
 *   - lock_acquire.rs  take_holder_lock (the OS lock on <lock>.holder)
 *   - lock_acquire.rs  publish (atomic create_new + hard_link)
 *   - lock_acquire.rs  read_owner
 *   - lock_acquire.rs  HeldLock::drop (read_owner nonce check + remove_file, then the OS lock)
 *   - lock_acquire.rs  try_acquire (bounded 2-attempt loop)
 *   - stale_holder.rs  classify_reflection_lock_holder (fail-closed)
 *
 * Compare and unlink are one step here because every remover holds the OS lock on
 * `<lock>.removal` across its read and its unlink, and publishing never overwrites.
 * `BugUncheckedReclaimRemove = TRUE` is the protocol without that: a file judged dead is
 * unlinked without looking again, and a successor published in between loses its lock.
 *
 * Processes in Plain have no holder lock (an older version). They judge every owner by its host and
 * pid. The others take the holder lock before they publish, and judge an owner that did the same by
 * the fact that they now hold it. Assumed, not checked: the OS lock is real (a network file system
 * may only pretend), and a pid is judged correctly on its own host.
 *)

EXTENDS Naturals

CONSTANTS
    Procs,                      \* e.g. {"p1", "p2", "p3"}
    Plain,                      \* Processes without a holder lock
    Remote,                     \* Processes whose host name differs from the others'
    MaxNonce,                   \* Bound on allocated nonces for finite BFS
    BugUncheckedReclaimRemove   \* TRUE unlinks without the removal lock

VARIABLES
    lockPresent,     \* Whether lock_path exists on disk
    lockOwner,       \* Owner proc recorded in lock file, or "none"
    lockNonce,       \* Nonce recorded in lock file (0 = none)
    lockHost,        \* Host recorded in lock file: "local" | "remote"
    lockReadable,    \* TRUE if parseable JSON LockRecord
    lockAged,        \* TRUE if age > INCOMPLETE_LOCK_GRACE_MS
    pc,              \* Per-process program counter
    myNonce,         \* Nonce allocated by proc for its current acquire/hold
    observedNonce,   \* Nonce read during read_owner before remove_file
    attempts,        \* try_acquire retry counter (0..2)
    nextNonce,       \* Monotonic nonce generator
    crashed,         \* Whether proc has crashed (dead)
    osLock           \* Proc that holds the OS lock on <lock>.holder, or "none"

vars == <<
    lockPresent, lockOwner, lockNonce, lockHost, lockReadable, lockAged,
    pc, myNonce, observedNonce, attempts, nextNonce, crashed, osLock
>>

PCStates == {
    "idle",
    "lost_read",
    "reclaim_remove",
    "holding",
    "releasing_read",
    "releasing_remove",
    "dead"
}

TypeOK ==
    /\ lockPresent \in BOOLEAN
    /\ lockOwner \in Procs \cup {"none"}
    /\ lockNonce \in 0..MaxNonce
    /\ lockHost \in {"local", "remote"}
    /\ lockReadable \in BOOLEAN
    /\ lockAged \in BOOLEAN
    /\ pc \in [Procs -> PCStates]
    /\ myNonce \in [Procs -> 0..MaxNonce]
    /\ observedNonce \in [Procs -> 0..MaxNonce]
    /\ attempts \in [Procs -> 0..2]
    /\ nextNonce \in 1..(MaxNonce + 1)
    /\ crashed \in [Procs -> BOOLEAN]
    /\ osLock \in Procs \cup {"none"}

Init ==
    /\ lockPresent = FALSE
    /\ lockOwner = "none"
    /\ lockNonce = 0
    /\ lockHost = "local"
    /\ lockReadable = TRUE
    /\ lockAged = FALSE
    /\ pc = [p \in Procs |-> "idle"]
    /\ myNonce = [p \in Procs |-> 0]
    /\ observedNonce = [p \in Procs |-> 0]
    /\ attempts = [p \in Procs |-> 0]
    /\ nextNonce = 1
    /\ crashed = [p \in Procs |-> FALSE]
    /\ osLock = "none"

HostOf(p) == IF p \in Remote THEN "remote" ELSE "local"

\* In try_acquire, past take_holder_lock
MayTry(p) == p \in Plain \/ osLock = p

\* The OS lock after p gives up whatever it holds
Unlocked(p) == IF osLock = p THEN "none" ELSE osLock

\* lock_acquire.rs freshness() as p sees it. For an owner with a holder lock, p asks no process
\* table: that p holds the lock is the proof.
IsProvenDead(p) ==
    IF ~lockReadable THEN
        lockAged
    ELSE IF lockOwner \notin Plain /\ p \notin Plain THEN
        osLock = p
    ELSE
        (lockHost = HostOf(p)) /\ (lockOwner \in Procs) /\ crashed[lockOwner]

\* lock_acquire.rs take_holder_lock succeeds when nobody holds it
TakeOsLock(p) ==
    /\ pc[p] = "idle"
    /\ ~crashed[p]
    /\ p \notin Plain
    /\ osLock = "none"
    /\ osLock' = p
    /\ UNCHANGED <<lockPresent, lockOwner, lockNonce, lockHost, lockReadable, lockAged,
                   pc, myNonce, observedNonce, attempts, nextNonce, crashed>>

\* lock_acquire.rs atomic publish succeeds when lock_path does not exist
PublishSuccess(p) ==
    /\ pc[p] = "idle"
    /\ ~crashed[p]
    /\ MayTry(p)
    /\ ~lockPresent
    /\ nextNonce <= MaxNonce
    /\ attempts[p] < 2
    /\ lockPresent' = TRUE
    /\ lockOwner' = p
    /\ lockNonce' = nextNonce
    /\ lockHost' = HostOf(p)
    /\ lockReadable' = TRUE
    /\ lockAged' = FALSE
    /\ pc' = [pc EXCEPT ![p] = "holding"]
    /\ myNonce' = [myNonce EXCEPT ![p] = nextNonce]
    /\ attempts' = [attempts EXCEPT ![p] = @ + 1]
    /\ nextNonce' = nextNonce + 1
    /\ UNCHANGED <<observedNonce, crashed, osLock>>

\* lock_acquire.rs atomic hard_link returns AlreadyExists
PublishLose(p) ==
    /\ pc[p] = "idle"
    /\ ~crashed[p]
    /\ MayTry(p)
    /\ lockPresent
    /\ attempts[p] < 2
    /\ pc' = [pc EXCEPT ![p] = "lost_read"]
    /\ attempts' = [attempts EXCEPT ![p] = @ + 1]
    /\ UNCHANGED <<lockPresent, lockOwner, lockNonce, lockHost, lockReadable, lockAged,
                   myNonce, observedNonce, nextNonce, crashed, osLock>>

\* lock_acquire.rs read_owner + freshness; contention ends try_acquire and frees the OS lock
ReadAndClassify(p) ==
    /\ pc[p] = "lost_read"
    /\ ~crashed[p]
    /\ IF lockPresent /\ IsProvenDead(p) THEN
           /\ observedNonce' = [observedNonce EXCEPT ![p] = lockNonce]
           /\ pc' = [pc EXCEPT ![p] = "reclaim_remove"]
           /\ UNCHANGED <<attempts, osLock>>
       ELSE
           /\ pc' = [pc EXCEPT ![p] = "idle"]
           /\ attempts' = [attempts EXCEPT ![p] = 0]
           /\ osLock' = Unlocked(p)
           /\ UNCHANGED observedNonce
    /\ UNCHANGED <<lockPresent, lockOwner, lockNonce, lockHost, lockReadable, lockAged,
                   myNonce, nextNonce, crashed>>

\* lock_acquire.rs remove_file(lock_path)
\*   BugUncheckedReclaimRemove = TRUE: unlink without looking again
\*   BugUncheckedReclaimRemove = FALSE: guarded compare-and-unlink by observedNonce
ReclaimRemove(p) ==
    /\ pc[p] = "reclaim_remove"
    /\ ~crashed[p]
    /\ IF BugUncheckedReclaimRemove THEN
           /\ lockPresent' = FALSE
           /\ lockOwner' = "none"
           /\ lockNonce' = 0
           /\ lockReadable' = TRUE
           /\ lockAged' = FALSE
           /\ pc' = [pc EXCEPT ![p] = "idle"]
       ELSE IF lockPresent /\ lockNonce = observedNonce[p] THEN
           /\ lockPresent' = FALSE
           /\ lockOwner' = "none"
           /\ lockNonce' = 0
           /\ lockReadable' = TRUE
           /\ lockAged' = FALSE
           /\ pc' = [pc EXCEPT ![p] = "idle"]
       ELSE
           /\ pc' = [pc EXCEPT ![p] = "idle"]
           /\ UNCHANGED <<lockPresent, lockOwner, lockNonce, lockReadable, lockAged>>
    /\ UNCHANGED <<lockHost, myNonce, observedNonce, attempts, nextNonce, crashed, osLock>>

\* lock_acquire.rs HeldLock::drop begins by reading the current owner nonce
ReleaseRead(p) ==
    /\ pc[p] = "holding"
    /\ ~crashed[p]
    /\ IF lockPresent /\ lockNonce = myNonce[p] THEN
           /\ observedNonce' = [observedNonce EXCEPT ![p] = lockNonce]
           /\ pc' = [pc EXCEPT ![p] = "releasing_remove"]
           /\ UNCHANGED <<attempts, myNonce, osLock>>
       ELSE
           /\ pc' = [pc EXCEPT ![p] = "idle"]
           /\ attempts' = [attempts EXCEPT ![p] = 0]
           /\ myNonce' = [myNonce EXCEPT ![p] = 0]
           /\ osLock' = Unlocked(p)
           /\ UNCHANGED observedNonce
    /\ UNCHANGED <<lockPresent, lockOwner, lockNonce, lockHost, lockReadable, lockAged,
                   nextNonce, crashed>>

\* lock_acquire.rs HeldLock::drop removes lock_path, then frees the OS lock. One step: in between
\* there is no lock file, and the OS lock only keeps others waiting.
ReleaseRemove(p) ==
    /\ pc[p] = "releasing_remove"
    /\ ~crashed[p]
    /\ IF lockPresent /\ lockNonce = observedNonce[p] THEN
           /\ lockPresent' = FALSE
           /\ lockOwner' = "none"
           /\ lockNonce' = 0
           /\ lockReadable' = TRUE
           /\ lockAged' = FALSE
       ELSE
           UNCHANGED <<lockPresent, lockOwner, lockNonce, lockReadable, lockAged>>
    /\ pc' = [pc EXCEPT ![p] = "idle"]
    /\ attempts' = [attempts EXCEPT ![p] = 0]
    /\ myNonce' = [myNonce EXCEPT ![p] = 0]
    /\ osLock' = Unlocked(p)
    /\ UNCHANGED <<lockHost, observedNonce, nextNonce, crashed>>

\* Process resets retry budget after bounded 2-attempt Contention return
ContentionReset(p) ==
    /\ pc[p] = "idle"
    /\ ~crashed[p]
    /\ attempts[p] = 2
    /\ attempts' = [attempts EXCEPT ![p] = 0]
    /\ osLock' = Unlocked(p)
    /\ UNCHANGED <<lockPresent, lockOwner, lockNonce, lockHost, lockReadable, lockAged,
                   pc, myNonce, observedNonce, nextNonce, crashed>>

\* At most one holder crashes while at least two live contenders remain
\* (models a dead owner left on disk while live peers race to reclaim it).
\* The system frees the OS lock of a dead process.
Crash(p) ==
    /\ pc[p] = "holding"
    /\ \A q \in Procs : ~crashed[q]
    /\ crashed' = [crashed EXCEPT ![p] = TRUE]
    /\ pc' = [pc EXCEPT ![p] = "dead"]
    /\ osLock' = Unlocked(p)
    /\ UNCHANGED <<lockPresent, lockOwner, lockNonce, lockHost, lockReadable, lockAged,
                   myNonce, observedNonce, attempts, nextNonce>>

\* Terminal stuttering when the finite nonce budget is exhausted and no lock is active
BudgetDone ==
    /\ nextNonce > MaxNonce
    /\ \A p \in Procs : pc[p] \in {"idle", "dead"}
    /\ ~lockPresent
    /\ UNCHANGED vars

Next ==
    \/ (\E p \in Procs :
            \/ TakeOsLock(p)
            \/ PublishSuccess(p)
            \/ PublishLose(p)
            \/ ReadAndClassify(p)
            \/ ReclaimRemove(p)
            \/ ReleaseRead(p)
            \/ ReleaseRemove(p)
            \/ ContentionReset(p)
            \/ Crash(p))
    \/ BudgetDone

Fairness ==
    \A p \in Procs :
        /\ WF_vars(ReadAndClassify(p))
        /\ WF_vars(ReclaimRemove(p))
        /\ WF_vars(ReleaseRead(p))
        /\ WF_vars(ReleaseRemove(p))
        /\ WF_vars(ContentionReset(p))

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety invariants
InvMutualExclusion ==
    \A p, q \in Procs :
        (pc[p] = "holding" /\ pc[q] = "holding") => p = q

InvHoldingHasLockFile ==
    \A p \in Procs :
        (pc[p] = "holding") => (lockPresent /\ lockOwner = p /\ lockNonce = myNonce[p])

\* Why a free OS lock proves an exit
InvHolderHasOsLock ==
    \A p \in Procs \ Plain :
        (pc[p] \in {"holding", "releasing_read", "releasing_remove"}) => osLock = p

InvDeadNeverHolds ==
    \A p \in Procs :
        crashed[p] => (pc[p] = "dead")

InvAttemptsBounded ==
    \A p \in Procs :
        attempts[p] \in 0..2

InvNoLockWhenOwnerNone ==
    ~lockPresent => (lockOwner = "none" /\ lockNonce = 0)

\* Liveness properties
LivenessReclaimCompletes ==
    \A p \in Procs :
        (pc[p] = "reclaim_remove") ~> (pc[p] = "idle")

LivenessReleaseCompletes ==
    \A p \in Procs :
        (pc[p] = "releasing_remove") ~> (pc[p] = "idle")

LivenessReadSettles ==
    \A p \in Procs :
        (pc[p] = "lost_read") ~> (pc[p] \in {"idle", "reclaim_remove"})

=========================================================================
