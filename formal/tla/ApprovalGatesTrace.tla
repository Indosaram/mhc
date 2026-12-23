---- MODULE ApprovalGatesTrace ----
(*
 * Trace validation harness for `crates/maho-approval-gates`.
 * Replays every NDJSON event emitted by `cargo test -p maho-approval-gates --features tla-trace`
 * and asserts that each recorded Rust transition is permitted by `ApprovalGates` and satisfies
 * all safety invariants.
 *)
EXTENDS ApprovalGates, ApprovalGatesTraceData

VARIABLE trace_idx

trace_vars == <<vars, trace_idx>>

TraceInit ==
    /\ Init
    /\ trace_idx = 1

\* Normalize non-question tool names from Rust tests (e.g. "AskUserQuestion") into OtherTools
NormTool(t) == IF t \in QuestionTools THEN t ELSE "other_tool"

\* Each recorded Rust call in `force_required` is verified as a 3-step micro-trace:
\*   1. Idle -> Intercepting (ReceiveCall with recorded inputs)
\*   2. Intercepting -> Executing/Done (MUST match the exact ApprovalGates action + recorded outputs!)
\*   3. Executing/Done -> Idle (advance trace_idx)
StepReceive ==
    /\ trace_idx <= Len(TraceEvents)
    /\ phase = "Idle"
    /\ LET ev == TraceEvents[trace_idx] IN
       /\ phase' = "Intercepting"
       /\ tool' = NormTool(ev.tool)
       /\ init_required' = ev.init_required
       /\ required' = ev.init_required
       /\ has_header_match' = ev.has_header_match
       /\ has_label_match' = ev.has_label_match
       /\ rule' = "none"
       /\ diagnostic' = "none"
       /\ mutated_other' = FALSE
       /\ leaked_text' = FALSE
       /\ outcome' = "none"
       /\ UNCHANGED trace_idx

StepValidateAction ==
    /\ trace_idx <= Len(TraceEvents)
    /\ phase = "Intercepting"
    /\ LET ev == TraceEvents[trace_idx] IN
       /\ (   (ev.action = "SkipNonQuestionTool" /\ SkipNonQuestionTool)
           \/ (ev.action = "SkipAlreadyRequired" /\ SkipAlreadyRequired)
           \/ (ev.action = "ForceByHeader"       /\ ForceByHeader)
           \/ (ev.action = "ForceByLabel"        /\ ForceByLabel)
           \/ (ev.action = "NoGateDetected"      /\ NoGateDetected)
          )
       \* Assert exact post-state agreement between Rust trace and TLA+ spec
       /\ required' = ev.required
       /\ rule' = ev.rule
       /\ diagnostic' = ev.diagnostic
       /\ UNCHANGED trace_idx

StepFinishCall ==
    /\ trace_idx <= Len(TraceEvents)
    /\ phase = "Executing"
    /\ TimeoutOrDismiss
    /\ UNCHANGED trace_idx

StepAdvance ==
    /\ trace_idx <= Len(TraceEvents)
    /\ phase = "Done"
    /\ ResetToIdle
    /\ trace_idx' = trace_idx + 1

TraceDone ==
    /\ trace_idx > Len(TraceEvents)
    /\ UNCHANGED trace_vars

TraceNext ==
    \/ StepReceive
    \/ StepValidateAction
    \/ StepFinishCall
    \/ StepAdvance
    \/ TraceDone

TraceSpec == TraceInit /\ [][TraceNext]_trace_vars /\ WF_trace_vars(StepReceive \/ StepValidateAction \/ StepFinishCall \/ StepAdvance)

\* Liveness: the entire Rust trace is replayed to completion without getting stuck
TraceCompletelyReplayed == <>(trace_idx > Len(TraceEvents))

====
