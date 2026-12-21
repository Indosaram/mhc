---- MODULE ServerProtocol ----
(*
 * Formal TLA+ specification for `crates/maho-server` connection, handshake,
 * request/cancellation, subscription encoder, and teardown lifecycle.
 *
 * Rust source mapping:
 *   - PROTOCOL_VERSION = 8                             : crates/maho-server/src/protocol/protocol.rs
 *   - valid_client_message / valid_server_message      : crates/maho-server/src/protocol/protocol.rs
 *   - Server::serve (handshake, version check, attach) : crates/maho-server/src/server/server.rs
 *   - Request dispatch / active map / cancel           : crates/maho-server/src/server/server.rs
 *   - Subscription reserve / encoder / unsubscribe     : crates/maho-server/src/server/server.rs
 *   - Disconnect / drain / join_next / silent release  : crates/maho-server/src/server/server.rs
 *   - Presentation::{attach_session, detach_session}   : crates/maho-server/src/server/server.rs
 *   - SessionRouter::{attach, remove, close}           : crates/maho-server/src/server/session_router.rs
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    ReqIds,                    \* Finite set of RPC request IDs, e.g. {"r1", "r2"}
    SubIds,                    \* Finite set of service subscription IDs, e.g. {"s1"}
    BugAllowRequestBeforeOpen  \* FALSE in normal model; TRUE in _Neg.cfg to verify non-vacuity

VARIABLES
    conn_state,        \* {"await_hello", "attaching", "open", "draining", "closed"} (server.rs)
    hello_version,     \* {"none", "valid", "bad"} (protocol.rs, server.rs)
    services_held,     \* BOOLEAN: host attach_client returned services handle (server.rs)
    attachment_held,   \* BOOLEAN: Presentation holds a SessionRouter attachment (server.rs)
    active_reqs,       \* SUBSET ReqIds: active map keys (server.rs)
    req_cancelled,     \* SUBSET ReqIds: requests whose CancelHandle was cancelled (server.rs)
    sub_reserved,      \* SUBSET SubIds: subscriptions BTreeSet (server.rs)
    sub_encoders,      \* SUBSET SubIds: encoders BTreeMap keys (server.rs)
    protocol_failed    \* BOOLEAN: connection exited via fail_protocol (server.rs)

vars == <<conn_state, hello_version, services_held, attachment_held,
          active_reqs, req_cancelled, sub_reserved, sub_encoders, protocol_failed>>

ConnStates == {"await_hello", "attaching", "open", "draining", "closed"}
HelloVersions == {"none", "valid", "bad"}

TypeOK ==
    /\ conn_state \in ConnStates
    /\ hello_version \in HelloVersions
    /\ services_held \in BOOLEAN
    /\ attachment_held \in BOOLEAN
    /\ active_reqs \subseteq ReqIds
    /\ req_cancelled \subseteq ReqIds
    /\ sub_reserved \subseteq SubIds
    /\ sub_encoders \subseteq SubIds
    /\ protocol_failed \in BOOLEAN

Init ==
    /\ conn_state = "await_hello"
    /\ hello_version = "none"
    /\ services_held = FALSE
    /\ attachment_held = FALSE
    /\ active_reqs = {}
    /\ req_cancelled = {}
    /\ sub_reserved = {}
    /\ sub_encoders = {}
    /\ protocol_failed = FALSE

\* ---- Handshake Phase (server.rs) ----

\* Client sends hello with valid PROTOCOL_VERSION = 8 (server.rs)
ClientHelloValid ==
    /\ conn_state = "await_hello"
    /\ hello_version' = "valid"
    /\ conn_state' = "attaching"
    /\ UNCHANGED <<services_held, attachment_held, active_reqs, req_cancelled,
                   sub_reserved, sub_encoders, protocol_failed>>

\* Client sends hello with unsupported version, non-hello first message, or times out (server.rs)
ClientHelloReject ==
    /\ conn_state = "await_hello"
    /\ hello_version' = "bad"
    /\ protocol_failed' = TRUE
    /\ conn_state' = "closed"
    /\ UNCHANGED <<services_held, attachment_held, active_reqs, req_cancelled,
                   sub_reserved, sub_encoders>>

\* Host attach_client succeeds and server sends hello response (server.rs)
AttachClientOk ==
    /\ conn_state = "attaching"
    /\ services_held' = TRUE
    /\ conn_state' = "open"
    /\ UNCHANGED <<hello_version, attachment_held, active_reqs, req_cancelled,
                   sub_reserved, sub_encoders, protocol_failed>>

\* Host attach_client fails or times out: services released if resolved late (server.rs)
AttachClientFail ==
    /\ conn_state = "attaching"
    /\ protocol_failed' = TRUE
    /\ conn_state' = "closed"
    /\ UNCHANGED <<hello_version, services_held, attachment_held, active_reqs,
                   req_cancelled, sub_reserved, sub_encoders>>

\* ---- Open Request / Cancel / Subscription Loop (server.rs) ----

\* Client sends a normal RPC request with a fresh request id (server.rs)
\* BugAllowRequestBeforeOpen bypasses the handshake gate to verify InvNoRequestsBeforeOpen non-vacuity.
ClientRequest(r) ==
    /\ (BugAllowRequestBeforeOpen \/ conn_state = "open")
    /\ conn_state \in {"await_hello", "attaching", "open"}
    /\ r \notin active_reqs
    /\ active_reqs' = active_reqs \cup {r}
    /\ UNCHANGED <<conn_state, hello_version, services_held, attachment_held,
                   req_cancelled, sub_reserved, sub_encoders, protocol_failed>>

\* Client cancels an active request matching target (server.rs)
ClientCancel(r) ==
    /\ conn_state = "open"
    /\ r \in active_reqs
    /\ r \notin req_cancelled
    /\ req_cancelled' = req_cancelled \cup {r}
    /\ UNCHANGED <<conn_state, hello_version, services_held, attachment_held,
                   active_reqs, sub_reserved, sub_encoders, protocol_failed>>

\* In-flight request completes (ok or cancelled/error) and removes itself from active (server.rs)
CompleteRequest(r) ==
    /\ conn_state \in {"open", "draining"}
    /\ r \in active_reqs
    /\ active_reqs' = active_reqs \ {r}
    /\ req_cancelled' = req_cancelled \ {r}
    /\ UNCHANGED <<conn_state, hello_version, services_held, attachment_held,
                   sub_reserved, sub_encoders, protocol_failed>>

\* Reserve a new subscription ID before spawning Subscribe (server.rs)
SubscribeReserve(s) ==
    /\ conn_state = "open"
    /\ s \notin sub_reserved
    /\ s \notin sub_encoders
    /\ sub_reserved' = sub_reserved \cup {s}
    /\ UNCHANGED <<conn_state, hello_version, services_held, attachment_held,
                   active_reqs, req_cancelled, sub_encoders, protocol_failed>>

\* Subscribe returns snapshot and installs ServiceStateEncoder (server.rs)
SubscribeInstallEncoder(s) ==
    /\ conn_state = "open"
    /\ s \in sub_reserved
    /\ s \notin sub_encoders
    /\ sub_encoders' = sub_encoders \cup {s}
    /\ UNCHANGED <<conn_state, hello_version, services_held, attachment_held,
                   active_reqs, req_cancelled, sub_reserved, protocol_failed>>

\* Subscribe fails and releases the reserved subscription ID (server.rs)
SubscribeFailRelease(s) ==
    /\ conn_state \in {"open", "draining"}
    /\ s \in sub_reserved
    /\ s \notin sub_encoders
    /\ sub_reserved' = sub_reserved \ {s}
    /\ UNCHANGED <<conn_state, hello_version, services_held, attachment_held,
                   active_reqs, req_cancelled, sub_encoders, protocol_failed>>

\* Unsubscribe succeeds and removes both encoder and reservation (server.rs)
UnsubscribeOk(s) ==
    /\ conn_state \in {"open", "draining"}
    /\ s \in sub_encoders
    /\ sub_encoders' = sub_encoders \ {s}
    /\ sub_reserved' = sub_reserved \ {s}
    /\ UNCHANGED <<conn_state, hello_version, services_held, attachment_held,
                   active_reqs, req_cancelled, protocol_failed>>

\* Presentation attaches a session via SessionRouter::attach (server.rs)
AttachSession ==
    /\ conn_state = "open"
    /\ ~attachment_held
    /\ attachment_held' = TRUE
    /\ UNCHANGED <<conn_state, hello_version, services_held, active_reqs,
                   req_cancelled, sub_reserved, sub_encoders, protocol_failed>>

\* Presentation detaches current session (server.rs) or router invalidates it (session_router.rs)
DetachSession ==
    /\ conn_state = "open"
    /\ attachment_held
    /\ attachment_held' = FALSE
    /\ UNCHANGED <<conn_state, hello_version, services_held, active_reqs,
                   req_cancelled, sub_reserved, sub_encoders, protocol_failed>>

\* ---- Drain & Teardown (server.rs) ----

\* Shutdown, disconnect, EOF, or post-hello protocol error triggers drain and cancels all active requests (server.rs)
BeginDrain(fail) ==
    /\ conn_state = "open"
    /\ fail \in BOOLEAN
    /\ conn_state' = "draining"
    /\ req_cancelled' = active_reqs
    /\ protocol_failed' = (protocol_failed \/ fail)
    /\ UNCHANGED <<hello_version, services_held, attachment_held, active_reqs,
                   sub_reserved, sub_encoders>>

\* All in-flight requests joined; release attachment silently and release services (server.rs)
FinishClose ==
    /\ conn_state = "draining"
    /\ active_reqs = {}
    /\ conn_state' = "closed"
    /\ attachment_held' = FALSE
    /\ services_held' = FALSE
    /\ req_cancelled' = {}
    /\ sub_reserved' = {}
    /\ sub_encoders' = {}
    /\ UNCHANGED <<hello_version, active_reqs, protocol_failed>>

Next ==
    \/ ClientHelloValid
    \/ ClientHelloReject
    \/ AttachClientOk
    \/ AttachClientFail
    \/ \E r \in ReqIds : ClientRequest(r)
    \/ \E r \in ReqIds : ClientCancel(r)
    \/ \E r \in ReqIds : CompleteRequest(r)
    \/ \E s \in SubIds : SubscribeReserve(s)
    \/ \E s \in SubIds : SubscribeInstallEncoder(s)
    \/ \E s \in SubIds : SubscribeFailRelease(s)
    \/ \E s \in SubIds : UnsubscribeOk(s)
    \/ AttachSession
    \/ DetachSession
    \/ \E fail \in BOOLEAN : BeginDrain(fail)
    \/ FinishClose
    \/ (conn_state = "closed" /\ UNCHANGED vars)

Fairness ==
    /\ \A r \in ReqIds : WF_vars(CompleteRequest(r))
    /\ WF_vars(FinishClose)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ======================== SAFETY INVARIANTS ========================

\* Handshake gate: no requests, subscriptions, or sessions before server hello is sent (server.rs)
InvNoRequestsBeforeOpen ==
    conn_state \in {"await_hello", "attaching"} =>
        /\ active_reqs = {}
        /\ req_cancelled = {}
        /\ sub_reserved = {}
        /\ sub_encoders = {}
        /\ ~attachment_held

\* Version strictness: only PROTOCOL_VERSION = 8 reaches attaching/open (server.rs, protocol.rs)
InvVersionStrictness ==
    conn_state \in {"attaching", "open"} => hello_version = "valid"

\* Only active requests may be marked cancelled (server.rs)
InvCancelSubsetActive ==
    req_cancelled \subseteq active_reqs

\* Every installed ServiceStateEncoder corresponds to a reserved subscription ID (server.rs)
InvEncoderImpliesReserved ==
    sub_encoders \subseteq sub_reserved

\* Draining marks every active request cancelled (server.rs)
InvDrainCancelsAllActive ==
    conn_state = "draining" => req_cancelled = active_reqs

\* Clean teardown: closed connections hold no active requests, attachments, services, or subscriptions (server.rs)
InvCleanClose ==
    conn_state = "closed" =>
        /\ active_reqs = {}
        /\ req_cancelled = {}
        /\ ~attachment_held
        /\ ~services_held
        /\ sub_reserved = {}
        /\ sub_encoders = {}

\* ======================== LIVENESS PROPERTIES ========================

\* Any draining connection eventually finishes closing (server.rs)
LivenessDrainCompletes ==
    [](conn_state = "draining" => <>(conn_state = "closed"))

\* Every active request eventually completes and leaves the active map (server.rs)
LivenessActiveRequestCompletes ==
    \A r \in ReqIds : [](r \in active_reqs => <>(r \notin active_reqs))

====
