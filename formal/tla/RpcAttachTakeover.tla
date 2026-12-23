------------------------- MODULE RpcAttachTakeover -------------------------
\* Formal model of RPC attach/takeover, durable admission line serialization,
\* and chain-count admission in `crates/maho-rpc` and `crates/maho-agent`.
\*
\* Source mapping (exact file:line references):
\* - `crates/maho-rpc/src/attach_takeover.rs`   take_over()
\* - `crates/maho-rpc/src/attach_takeover.rs`    ledger.take_over() commit
\* - `crates/maho-rpc/src/attach_takeover.rs`    host.after_commit_refusal()
\* - `crates/maho-rpc/src/attach_takeover.rs`    host.attach()
\* - `crates/maho-rpc/src/attach_takeover.rs`    host.take_other_holds() & session_released
\* - `crates/maho-rpc/src/attach_ledger.rs`      decode_holder() (generation >= 1)
\* - `crates/maho-rpc/src/attach_ledger.rs`     AttachLedger::take_over()
\* - `crates/maho-rpc/src/attach_ledger.rs`    idempotent return when current.holder == holder
\* - `crates/maho-rpc/src/attach_ledger.rs`        generation: current.generation + 1
\* - `crates/maho-rpc/src/chain_admission.rs`    admit_input_chain()
\* - `crates/maho-agent/src/durable/store_admission.rs` AdmissionLine::admit()
\* - `crates/maho-agent/src/execution/chain_count.rs`   admit_chain_call()
\*
\* Note on atomicity: `host.attach()` and `host.take_other_holds()`
\* are both synchronous `fn` calls on `&mut dyn TakeoverHost` with no
\* `.await` between them, so they are modeled together in `HostAttachAndDrain`.
\* A prior model splitting lines 72 and 75 across an interleaving point produced
\* a counterexample violating `InvHostOwnerHasHold` (146 distinct states, depth 8).

EXTENDS Integers, FiniteSets

CONSTANTS
    Holders,              \* Set of client holder IDs (e.g., {"h1", "h2"})
    MaxGen,               \* Bound on durable generation for finite model checking
    ChainLimit,           \* threads.chainCountLimit (chain_admission.rs)
    MaxChainCount,        \* Bound on incoming chainCount values
    BugSkipAdmissionLock  \* TRUE injects a bug bypassing AdmissionLine::admit (store_admission.rs)

None == "none"

VARIABLES
    in_admission,         \* SUBSET Holders currently inside AdmissionLine::admit
    ledger_holder,        \* Durable AttachHolder.holder or "none" (attach_ledger.rs)
    ledger_gen,           \* Durable AttachHolder.generation: 0 (absent) or 1..MaxGen (attach_ledger.rs)
    host_owner,           \* In-memory host owner after host.attach() (attach_takeover.rs)
    holds,                \* [Holders -> {0, 1}] live connection holds (attach_takeover.rs)
    pc,                   \* [Holders -> {"idle", "read_ledger", "committed"}]
    read_holder,          \* Snapshot of ledger_holder read inside take_over (attach_ledger.rs)
    read_gen,             \* Snapshot of ledger_gen read inside take_over (attach_ledger.rs)
    admitted_chain_count, \* Last admitted chainCount (chain_admission.rs)
    last_gen,             \* Ghost: highest generation ever committed
    stale_overwrite       \* Ghost: TRUE if a commit overwrote with generation <= current ledger_gen

vars == <<in_admission, ledger_holder, ledger_gen, host_owner, holds,
          pc, read_holder, read_gen, admitted_chain_count, last_gen, stale_overwrite>>

HolderOpt == Holders \cup {None}
PcStates == {"idle", "read_ledger", "committed"}

TypeOK ==
    /\ in_admission \subseteq Holders
    /\ ledger_holder \in HolderOpt
    /\ ledger_gen \in 0..MaxGen
    /\ host_owner \in HolderOpt
    /\ holds \in [Holders -> {0, 1}]
    /\ pc \in [Holders -> PcStates]
    /\ read_holder \in [Holders -> HolderOpt]
    /\ read_gen \in [Holders -> 0..MaxGen]
    /\ admitted_chain_count \in 0..MaxChainCount
    /\ last_gen \in 0..MaxGen
    /\ stale_overwrite \in BOOLEAN

Init ==
    /\ in_admission = {}
    /\ ledger_holder = None
    /\ ledger_gen = 0
    /\ host_owner = None
    /\ holds = [h \in Holders |-> 0]
    /\ pc = [h \in Holders |-> "idle"]
    /\ read_holder = [h \in Holders |-> None]
    /\ read_gen = [h \in Holders |-> 0]
    /\ admitted_chain_count = 0
    /\ last_gen = 0
    /\ stale_overwrite = FALSE

\* Step 1: Enter AdmissionLine::admit and read existing holder document
\* (`attach_ledger.rs`, `store_admission.rs`).
StartTakeOver(h) ==
    /\ pc[h] = "idle"
    /\ ledger_gen < MaxGen
    /\ (BugSkipAdmissionLock \/ in_admission = {})
    /\ in_admission' = in_admission \cup {h}
    /\ read_holder' = [read_holder EXCEPT ![h] = ledger_holder]
    /\ read_gen' = [read_gen EXCEPT ![h] = ledger_gen]
    /\ pc' = [pc EXCEPT ![h] = "read_ledger"]
    /\ UNCHANGED <<ledger_holder, ledger_gen, host_owner, holds,
                   admitted_chain_count, last_gen, stale_overwrite>>

\* Step 2a: Idempotent takeover when current.holder == holder
\* (`attach_ledger.rs`).
CommitTakeOverIdempotent(h) ==
    /\ pc[h] = "read_ledger"
    /\ read_holder[h] = h
    /\ in_admission' = in_admission \ {h}
    /\ pc' = [pc EXCEPT ![h] = "committed"]
    /\ UNCHANGED <<ledger_holder, ledger_gen, host_owner, holds,
                   read_holder, read_gen, admitted_chain_count, last_gen, stale_overwrite>>

\* Step 2b: New holder takeover: increment generation and commit Append+Put
\* (`attach_ledger.rs`).
CommitTakeOverNew(h) ==
    /\ pc[h] = "read_ledger"
    /\ read_holder[h] # h
    /\ read_gen[h] < MaxGen
    /\ LET next_gen == read_gen[h] + 1
       IN /\ ledger_holder' = h
          /\ ledger_gen' = next_gen
          /\ last_gen' = IF next_gen > last_gen THEN next_gen ELSE last_gen
          /\ stale_overwrite' = (stale_overwrite \/ next_gen <= ledger_gen)
    /\ in_admission' = in_admission \ {h}
    /\ pc' = [pc EXCEPT ![h] = "committed"]
    /\ UNCHANGED <<host_owner, holds, read_holder, read_gen, admitted_chain_count>>

\* Step 3a: Synchronous host.attach() + host.take_other_holds() after ledger commit
\* (`attach_takeover.rs`).
HostAttachAndDrain(h) ==
    /\ pc[h] = "committed"
    /\ host_owner' = h
    /\ holds' = [x \in Holders |-> IF x = h THEN 1 ELSE 0]
    /\ pc' = [pc EXCEPT ![h] = "idle"]
    /\ UNCHANGED <<in_admission, ledger_holder, ledger_gen, read_holder, read_gen,
                   admitted_chain_count, last_gen, stale_overwrite>>

\* Step 3b: host.after_commit_refusal() or host.attach() error returns early
\* AFTER ledger commit (`attach_takeover.rs`).
\* Note: durable ledger_holder may diverge from in-memory host_owner here.
HostAfterCommitRefusal(h) ==
    /\ pc[h] = "committed"
    /\ pc' = [pc EXCEPT ![h] = "idle"]
    /\ UNCHANGED <<in_admission, ledger_holder, ledger_gen, host_owner, holds,
                   read_holder, read_gen, admitted_chain_count, last_gen, stale_overwrite>>

\* Independent RPC chain-count admission decision
\* (`chain_admission.rs`, `chain_count.rs`).
AdmitChainCall(c) ==
    /\ c \in 1..MaxChainCount
    /\ c <= ChainLimit
    /\ admitted_chain_count' = c
    /\ UNCHANGED <<in_admission, ledger_holder, ledger_gen, host_owner, holds,
                   pc, read_holder, read_gen, last_gen, stale_overwrite>>

Next ==
    \/ \E h \in Holders :
        \/ StartTakeOver(h)
        \/ CommitTakeOverIdempotent(h)
        \/ CommitTakeOverNew(h)
        \/ HostAttachAndDrain(h)
        \/ HostAfterCommitRefusal(h)
    \/ \E c \in 1..MaxChainCount : AdmitChainCall(c)

Fairness ==
    \A h \in Holders :
        /\ WF_vars(CommitTakeOverIdempotent(h))
        /\ WF_vars(CommitTakeOverNew(h))
        /\ WF_vars(HostAttachAndDrain(h) \/ HostAfterCommitRefusal(h))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---- Safety Invariants ----

\* AdmissionLine serializes durable ledger mutations (`store_admission.rs`).
InvAdmissionMutex == Cardinality(in_admission) <= 1

\* No concurrent takeover overwrites a committed generation with <= current generation.
InvNoStaleOverwrite == ~stale_overwrite

\* Durable generation never decreases (`attach_ledger.rs`).
InvMonotonicGen == ledger_gen >= last_gen

\* decode_holder requires generation >= 1 whenever a holder record exists (`attach_ledger.rs`).
InvGenPositiveWhenHeld == (ledger_holder # None) <=> (ledger_gen >= 1)

\* At most one holder owns the session at any point (`attach_takeover.rs`).
InvSingleActiveOwner == Cardinality({x \in Holders : holds[x] = 1}) <= 1

\* Whenever an in-memory host owner exists, it retains its hold.
InvHostOwnerHasHold == (host_owner # None) => (holds[host_owner] = 1)

\* Admitted chainCount never exceeds ChainLimit (`chain_count.rs`).
InvChainBounded == admitted_chain_count <= ChainLimit

\* ---- Liveness Properties ----

LivenessAdmissionCompletes ==
    \A h \in Holders : (pc[h] = "read_ledger") ~> (pc[h] # "read_ledger")

LivenessCommitSettles ==
    \A h \in Holders : (pc[h] = "committed") ~> (pc[h] = "idle")

=============================================================================
