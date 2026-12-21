---------------------------- MODULE IsolationSlot ----------------------------
\* Who may use one isolation slot (`<root>/t<digest>`) when several processes prepare the same task
\* or sweep leftovers.
\*
\* Source: crates/maho-isolation/src/lifecycle.rs prepare(), owner.rs lock_slots(), clear_stale().
\* Under the slot lock, looking at the owner and then clearing or claiming the directory is one step.
\* BugNoSlotLock = TRUE splits them, as the code did before the lock.

EXTENDS Naturals, FiniteSets

CONSTANTS Procs, BugNoSlotLock

VARIABLES
    owner,    \* Process named by the slot's marker, or "none" when there is no directory
    alive,    \* Processes still running
    using,    \* Processes whose task runs in the slot
    cleared   \* Processes that found the slot free and have yet to claim it (bug only)

vars == <<owner, alive, using, cleared>>

TypeOK ==
    /\ owner \in Procs \cup {"none"}
    /\ alive \subseteq Procs
    /\ using \subseteq Procs
    /\ cleared \subseteq Procs

Init ==
    /\ owner = "none"
    /\ alive = Procs
    /\ using = {}
    /\ cleared = {}

Free == owner \notin alive

Prepare(p) ==
    /\ ~BugNoSlotLock
    /\ p \in alive \ using
    /\ Free
    /\ owner' = p
    /\ using' = using \cup {p}
    /\ UNCHANGED <<alive, cleared>>

Look(p) ==
    /\ BugNoSlotLock
    /\ p \in alive \ (using \cup cleared)
    /\ Free
    /\ cleared' = cleared \cup {p}
    /\ UNCHANGED <<owner, alive, using>>

Claim(p) ==
    /\ p \in cleared \cap alive
    /\ owner' = p
    /\ using' = using \cup {p}
    /\ cleared' = cleared \ {p}
    /\ UNCHANGED alive

Finish(p) ==
    /\ p \in using
    /\ owner' = "none"
    /\ using' = using \ {p}
    /\ UNCHANGED <<alive, cleared>>

Crash(p) ==
    /\ p \in alive
    /\ alive' = alive \ {p}
    /\ using' = using \ {p}
    /\ cleared' = cleared \ {p}
    /\ UNCHANGED owner

Sweep ==
    /\ owner # "none"
    /\ Free
    /\ owner' = "none"
    /\ UNCHANGED <<alive, using, cleared>>

AllGone == alive = {} /\ owner = "none" /\ UNCHANGED vars

Next ==
    \/ \E p \in Procs : Prepare(p) \/ Look(p) \/ Claim(p) \/ Finish(p) \/ Crash(p)
    \/ Sweep
    \/ AllGone

Spec == Init /\ [][Next]_vars

InvOneUser == Cardinality(using) <= 1
InvUserOwnsSlot == \A p \in using : owner = p

=============================================================================
