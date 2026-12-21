---- MODULE GatewayInbox ----
(*
 * Formal TLA+ specification for `crates/maho-gateway`.
 *
 * Rust source mapping:
 *   - Store::{register, unregister, resolve, deliver, pending} : crates/maho-gateway/src/store.rs
 *   - Receiver::poll_once                                      : crates/maho-gateway/src/message.rs
 *   - tools::send (hop limit + self-target refusal)            : crates/maho-gateway/src/tools.rs
 *   - State::{start, stop} + Input hop reset                   : crates/maho-gateway/src/extension.rs
 *   - Cleanroom spec                                           : docs/cleanroom/specs/gateway.md
 *)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    Sessions,           \* Finite set of session IDs, e.g. {"s1", "s2"}
    MaxHops,            \* e.g. 2 (default 3 in Settings, settings.rs)
    MaxMsgId,           \* Finite bound on generated delivery IDs, e.g. 2
    BugAllowHopExceed   \* FALSE in normal model; TRUE in _Neg.cfg to verify non-vacuity

VARIABLES
    live,               \* SUBSET Sessions: currently registered live sessions (store.rs)
    inbox,              \* [Sessions -> SUBSET [id: 1..MaxMsgId, from: Sessions \cup {"cli"}, hop: 1..(MaxHops+1)]]
    delivered_ledger,   \* [Sessions -> SUBSET (1..MaxMsgId)]: Receiver.delivered per process (message.rs)
    delivered_count,    \* [1..MaxMsgId -> Nat]: total times each delivery_id was handed to engine
    session_hop,        \* [Sessions -> 0..(MaxHops+1)]: AtomicU32 hop per session (extension.rs)
    next_id             \* 1..(MaxMsgId+1): fresh delivery_id generator (store.rs)

vars == <<live, inbox, delivered_ledger, delivered_count, session_hop, next_id>>

MsgIds == 1..MaxMsgId
MsgRecord == [id: MsgIds, from: Sessions \cup {"cli"}, hop: 1..(MaxHops + 1)]

TypeOK ==
    /\ live \subseteq Sessions
    /\ inbox \in [Sessions -> SUBSET MsgRecord]
    /\ delivered_ledger \in [Sessions -> SUBSET MsgIds]
    /\ delivered_count \in [MsgIds -> Nat]
    /\ session_hop \in [Sessions -> 0..(MaxHops + 1)]
    /\ next_id \in 1..(MaxMsgId + 1)

Init ==
    /\ live = Sessions
    /\ inbox = [s \in Sessions |-> {}]
    /\ delivered_ledger = [s \in Sessions |-> {}]
    /\ delivered_count = [m \in MsgIds |-> 0]
    /\ session_hop = [s \in Sessions |-> 0]
    /\ next_id = 1

\* Session unregisters on shutdown (extension.rs, store.rs)
UnregisterSession(s) ==
    /\ s \in live
    /\ live' = live \ {s}
    /\ UNCHANGED <<inbox, delivered_ledger, delivered_count, session_hop, next_id>>

\* Session registers / restarts (extension.rs, store.rs)
RegisterSession(s) ==
    /\ s \notin live
    /\ live' = live \cup {s}
    /\ UNCHANGED <<inbox, delivered_ledger, delivered_count, session_hop, next_id>>

\* Agent-to-agent send via tools::send (tools.rs)
\* Enforces: target \in live, target /= caller (store.rs), hop = caller.hop + 1 <= MaxHops (tools.rs)
AgentSend(caller, target) ==
    /\ next_id <= MaxMsgId
    /\ caller \in live
    /\ target \in live
    /\ target /= caller
    /\ LET h == session_hop[caller] + 1 IN
       /\ (BugAllowHopExceed \/ h <= MaxHops)
       /\ h <= MaxHops + 1
       /\ inbox' = [inbox EXCEPT ![target] = @ \cup {[id |-> next_id, from |-> caller, hop |-> h]}]
       /\ next_id' = next_id + 1
       /\ UNCHANGED <<live, delivered_ledger, delivered_count, session_hop>>

\* Resolve -> deliver window (tools.rs):
\* `target` passed store::resolve() while live, then unregistered before
\* store::deliver() wrote the delivery file atomically.
\* Permitted by docs/cleanroom/specs/gateway.md (§2-§6) and store.rs:
\* unregister removes only the endpoint record and preserves inbox[target]
\* for pending deliveries. When `target` re-registers, Receiver::poll_once
\* drains pending TOCTOU deliveries at-most-once.
AgentSendToctou(caller, target) ==
    /\ next_id <= MaxMsgId
    /\ caller \in live
    /\ target \notin live
    /\ target /= caller
    /\ LET h == session_hop[caller] + 1 IN
       /\ (BugAllowHopExceed \/ h <= MaxHops)
       /\ h <= MaxHops + 1
       /\ inbox' = [inbox EXCEPT ![target] = @ \cup {[id |-> next_id, from |-> caller, hop |-> h]}]
       /\ next_id' = next_id + 1
       /\ UNCHANGED <<live, delivered_ledger, delivered_count, session_hop>>

\* Shell CLI send (`mhc gateway send`): hop = 1, sender = "cli" (docs/cleanroom/specs/gateway.md §7)
CliSend(target) ==
    /\ next_id <= MaxMsgId
    /\ target \in live
    /\ inbox' = [inbox EXCEPT ![target] = @ \cup {[id |-> next_id, from |-> "cli", hop |-> 1]}]
    /\ next_id' = next_id + 1
    /\ UNCHANGED <<live, delivered_ledger, delivered_count, session_hop>>

\* Receiver::poll_once delivers one unseen message successfully (message.rs, extension.rs)
PollDeliverOk(s) ==
    /\ s \in live
    /\ \E m \in inbox[s] :
        /\ m.id \notin delivered_ledger[s]
        /\ delivered_ledger' = [delivered_ledger EXCEPT ![s] = @ \cup {m.id}]
        /\ delivered_count' = [delivered_count EXCEPT ![m.id] = @ + 1]
        /\ inbox' = [inbox EXCEPT ![s] = @ \ {m}]
        /\ session_hop' = [session_hop EXCEPT ![s] = m.hop]
        /\ UNCHANGED <<live, next_id>>

\* Receiver::poll_once skips a duplicate delivery_id already in ledger and removes file (message.rs)
PollSkipDuplicate(s) ==
    /\ s \in live
    /\ \E m \in inbox[s] :
        /\ m.id \in delivered_ledger[s]
        /\ inbox' = [inbox EXCEPT ![s] = @ \ {m}]
        /\ UNCHANGED <<live, delivered_ledger, delivered_count, session_hop, next_id>>

\* Receiver::poll_once encounters send() failure: leaves file in inbox, no ledger update (message.rs)
PollDeliverFail(s) ==
    /\ s \in live
    /\ inbox[s] /= {}
    /\ UNCHANGED vars

\* Non-extension user input resets session hop counter to 0 (extension.rs)
UserInputResetHop(s) ==
    /\ s \in live
    /\ session_hop[s] > 0
    /\ session_hop' = [session_hop EXCEPT ![s] = 0]
    /\ UNCHANGED <<live, inbox, delivered_ledger, delivered_count, next_id>>

Next ==
    \/ \E s \in Sessions : UnregisterSession(s)
    \/ \E s \in Sessions : RegisterSession(s)
    \/ \E c \in Sessions, t \in Sessions : AgentSend(c, t)
    \/ \E c \in Sessions, t \in Sessions : AgentSendToctou(c, t)
    \/ \E t \in Sessions : CliSend(t)
    \/ \E s \in Sessions : PollDeliverOk(s)
    \/ \E s \in Sessions : PollSkipDuplicate(s)
    \/ \E s \in Sessions : PollDeliverFail(s)
    \/ \E s \in Sessions : UserInputResetHop(s)

Fairness ==
    /\ \A s \in Sessions : WF_vars(PollDeliverOk(s) \/ PollSkipDuplicate(s))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ======================== SAFETY INVARIANTS ========================

\* No self-addressed delivery ever enters any inbox (store.rs)
InvNoSelfDelivery ==
    \A s \in Sessions : \A m \in inbox[s] : m.from /= s

\* Relay loop prevention: no delivery ever exceeds MaxHops (tools.rs)
InvHopBounded ==
    /\ \A s \in Sessions : \A m \in inbox[s] : (m.hop >= 1 /\ m.hop <= MaxHops)
    /\ \A s \in Sessions : session_hop[s] <= MaxHops

\* At-most-once delivery per delivery_id (message.rs)
InvAtMostOnceDelivery ==
    \A id \in MsgIds : delivered_count[id] <= 1

\* Ledger consistency: every id in a session's ledger was delivered exactly once
InvLedgerConsistent ==
    \A s \in Sessions : \A id \in delivered_ledger[s] : delivered_count[id] = 1

\* ======================== LIVENESS PROPERTIES ========================

\* If a session stays live and has pending deliveries, its inbox is eventually drained
\* (checked under fairness of PollDeliverOk \/ PollSkipDuplicate when session remains live)
LivenessInboxEventuallyDrains ==
    \A s \in Sessions : []((s \in live /\ inbox[s] /= {}) => <>(inbox[s] = {} \/ s \notin live))

====
