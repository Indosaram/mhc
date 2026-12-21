---- MODULE ApprovalGates ----
(*
 * Formal TLA+ specification for `crates/maho-approval-gates`.
 *
 * Rust source mapping:
 *   - QUESTION_TOOL_NAMES : crates/maho-approval-gates/src/lib.rs
 *   - GateRule            : crates/maho-approval-gates/src/lib.rs
 *   - GateDiagnostic      : crates/maho-approval-gates/src/lib.rs
 *   - detect_gate         : crates/maho-approval-gates/src/lib.rs
 *   - force_required      : crates/maho-approval-gates/src/lib.rs
 *   - ApprovalGates       : crates/maho-approval-gates/src/lib.rs
 *   - Cleanroom spec      : docs/cleanroom/specs/question-gates.md
 *)
EXTENDS Naturals, Sequences

CONSTANTS
    QuestionTools,       \* {"ask_user_question", "request_user_input"}
    OtherTools,          \* {"write", "bash"}
    BugSkipLabelRule     \* FALSE in normal model; TRUE in _Neg.cfg to verify non-vacuity

VARIABLES
    phase,               \* "Idle" | "Intercepting" | "Executing" | "Done"
    tool,                \* Tool name of current call (or "none")
    init_required,       \* Initial `required` flag on incoming tool input
    required,            \* Effective `required` flag after interceptor
    has_header_match,    \* Whether any question header matches APPROVAL_HEADERS (lib.rs)
    has_label_match,     \* Whether any option label matches APPROVAL_LABEL_WORDS (lib.rs)
    rule,                \* "none" | "header" | "label" (GateRule, lib.rs)
    diagnostic,          \* "none" | "emitted" (GateDiagnostic, lib.rs)
    mutated_other,       \* Whether any non-`required` field was mutated
    leaked_text,         \* Whether question/option text leaked into diagnostic
    outcome              \* "none" | "passthrough" | "answered" | "blocked_do_not_act" | "unanswered_continue"

vars == <<phase, tool, init_required, required, has_header_match, has_label_match,
          rule, diagnostic, mutated_other, leaked_text, outcome>>

AllTools == QuestionTools \cup OtherTools

TypeOK ==
    /\ phase \in {"Idle", "Intercepting", "Executing", "Done"}
    /\ tool \in AllTools \cup {"none"}
    /\ init_required \in BOOLEAN
    /\ required \in BOOLEAN
    /\ has_header_match \in BOOLEAN
    /\ has_label_match \in BOOLEAN
    /\ rule \in {"none", "header", "label"}
    /\ diagnostic \in {"none", "emitted"}
    /\ mutated_other \in BOOLEAN
    /\ leaked_text \in BOOLEAN
    /\ outcome \in {"none", "passthrough", "answered", "blocked_do_not_act", "unanswered_continue"}

Init ==
    /\ phase = "Idle"
    /\ tool = "none"
    /\ init_required = FALSE
    /\ required = FALSE
    /\ has_header_match = FALSE
    /\ has_label_match = FALSE
    /\ rule = "none"
    /\ diagnostic = "none"
    /\ mutated_other = FALSE
    /\ leaked_text = FALSE
    /\ outcome = "none"

\* A new tool_call event arrives at ApprovalGates::register handler (lib.rs)
ReceiveCall ==
    /\ phase = "Idle"
    /\ \E t \in AllTools, req \in BOOLEAN, hm \in BOOLEAN, lm \in BOOLEAN :
        /\ phase' = "Intercepting"
        /\ tool' = t
        /\ init_required' = req
        /\ required' = req
        /\ has_header_match' = hm
        /\ has_label_match' = lm
        /\ rule' = "none"
        /\ diagnostic' = "none"
        /\ mutated_other' = FALSE
        /\ leaked_text' = FALSE
        /\ outcome' = "none"

\* Guard 1: !QUESTION_TOOL_NAMES.contains(&tool_name) -> None (lib.rs)
SkipNonQuestionTool ==
    /\ phase = "Intercepting"
    /\ tool \notin QuestionTools
    /\ phase' = "Done"
    /\ outcome' = "passthrough"
    /\ UNCHANGED <<tool, init_required, required, has_header_match, has_label_match,
                   rule, diagnostic, mutated_other, leaked_text>>

\* Guard 2: input.required == Some(true) -> None (lib.rs)
SkipAlreadyRequired ==
    /\ phase = "Intercepting"
    /\ tool \in QuestionTools
    /\ required = TRUE
    /\ phase' = "Executing"
    /\ UNCHANGED <<tool, init_required, required, has_header_match, has_label_match,
                   rule, diagnostic, mutated_other, leaked_text, outcome>>

\* Pass 1: header rule checked across all questions first (lib.rs)
ForceByHeader ==
    /\ phase = "Intercepting"
    /\ tool \in QuestionTools
    /\ required = FALSE
    /\ has_header_match = TRUE
    /\ required' = TRUE
    /\ rule' = "header"
    /\ diagnostic' = "emitted"
    /\ phase' = "Executing"
    /\ UNCHANGED <<tool, init_required, has_header_match, has_label_match,
                   mutated_other, leaked_text, outcome>>

\* Pass 2: label rule checked only if no header matched (lib.rs)
ForceByLabel ==
    /\ phase = "Intercepting"
    /\ tool \in QuestionTools
    /\ required = FALSE
    /\ has_header_match = FALSE
    /\ has_label_match = TRUE
    /\ required' = IF BugSkipLabelRule THEN FALSE ELSE TRUE
    /\ rule' = "label"
    /\ diagnostic' = "emitted"
    /\ phase' = "Executing"
    /\ UNCHANGED <<tool, init_required, has_header_match, has_label_match,
                   mutated_other, leaked_text, outcome>>

\* No gate detected: input untouched (lib.rs)
NoGateDetected ==
    /\ phase = "Intercepting"
    /\ tool \in QuestionTools
    /\ required = FALSE
    /\ has_header_match = FALSE
    /\ has_label_match = FALSE
    /\ phase' = "Executing"
    /\ UNCHANGED <<tool, init_required, required, has_header_match, has_label_match,
                   rule, diagnostic, mutated_other, leaked_text, outcome>>

\* Downstream ask-user builtin execution (docs/cleanroom/specs/question-gates.md §1)
UserAnswers ==
    /\ phase = "Executing"
    /\ phase' = "Done"
    /\ outcome' = "answered"
    /\ UNCHANGED <<tool, init_required, required, has_header_match, has_label_match,
                   rule, diagnostic, mutated_other, leaked_text>>

TimeoutOrDismiss ==
    /\ phase = "Executing"
    /\ phase' = "Done"
    /\ outcome' = IF required THEN "blocked_do_not_act" ELSE "unanswered_continue"
    /\ UNCHANGED <<tool, init_required, required, has_header_match, has_label_match,
                   rule, diagnostic, mutated_other, leaked_text>>

\* Return to Idle for next tool_call in the session (stateless handler, lib.rs)
ResetToIdle ==
    /\ phase = "Done"
    /\ phase' = "Idle"
    /\ tool' = "none"
    /\ init_required' = FALSE
    /\ required' = FALSE
    /\ has_header_match' = FALSE
    /\ has_label_match' = FALSE
    /\ rule' = "none"
    /\ diagnostic' = "none"
    /\ mutated_other' = FALSE
    /\ leaked_text' = FALSE
    /\ outcome' = "none"

Next ==
    \/ ReceiveCall
    \/ SkipNonQuestionTool
    \/ SkipAlreadyRequired
    \/ ForceByHeader
    \/ ForceByLabel
    \/ NoGateDetected
    \/ UserAnswers
    \/ TimeoutOrDismiss
    \/ ResetToIdle

Fairness ==
    /\ WF_vars(SkipNonQuestionTool)
    /\ WF_vars(SkipAlreadyRequired)
    /\ WF_vars(ForceByHeader)
    /\ WF_vars(ForceByLabel)
    /\ WF_vars(NoGateDetected)
    /\ WF_vars(UserAnswers \/ TimeoutOrDismiss)
    /\ WF_vars(ResetToIdle)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ======================== SAFETY INVARIANTS ========================

\* Header rule ALWAYS takes precedence over label rule (lib.rs)
InvHeaderBeatsLabel ==
    (rule = "label") => ~has_header_match

\* Fail-closed: an approval gate question can NEVER continue unanswered
InvFailClosedOnApprovalGate ==
    (phase = "Done" /\ tool \in QuestionTools /\ (has_header_match \/ has_label_match))
        => (outcome /= "unanswered_continue")

\* Non-question tools are never modified and never emit a diagnostic (lib.rs)
InvNonQuestionToolUntouched ==
    (tool \in OtherTools) => (required = init_required /\ diagnostic = "none" /\ rule = "none")

\* Inputs already marked `required: true` never emit a diagnostic (lib.rs)
InvAlreadyRequiredNoDiagnostic ==
    (init_required = TRUE) => (diagnostic = "none" /\ rule = "none")

\* Interceptor never mutates unrelated fields and never leaks question/option text
InvNoUnrelatedMutationOrLeak ==
    ~mutated_other /\ ~leaked_text

\* `required` is monotonic: never downgraded from TRUE to FALSE
InvRequiredMonotonic ==
    init_required => required

\* ======================== LIVENESS PROPERTIES ========================

\* Every intercepted call eventually reaches Done
LivenessEventuallyDone ==
    []((phase = "Intercepting") => <>(phase = "Done"))

====
