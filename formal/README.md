# Formal checks

`scripts/verify-formal.sh [tla|trace|kani]` runs three independent things. It is not part of
`scripts/verify-local.sh`: it needs java with `tla2tools.jar`, python3 and `cargo-kani`.

These checks cover the protocols and functions listed here and nothing else. A crate that appears
below is not "verified": only the named property is, within the stated bounds.

## TLA+ models (`tla/`)

Hand-written models of small protocols, explored exhaustively by TLC for the finite constants in each
`.cfg`. Nothing ties a model to the Rust code except the person who edits both, so change the model
together with the code it names. Each `_Neg.cfg` switches one bug on and must break the invariant it
lists; this shows that the invariant can fail, not that the model matches the code.

| Model | Code | Main property |
| --- | --- | --- |
| `AgentLoop` | `maho-agent` | tools are dispatched only after the step is released |
| `ApprovalGates` | `maho-approval-gates` | a question that is an approval gate becomes `required` |
| `CoreSession` | `maho-core` work barrier, write fence | barrier depth equals the guards held |
| `GatewayInbox` | `maho-gateway` | hop limit, no delivery to self, at most one delivery per message |
| `IsolationLifecycle` | `maho-isolation` | a sweep never removes a live or just created slot |
| `IsolationSlot` | `maho-isolation` slot lock | at most one process uses a slot |
| `MemoryStore` | `maho-memory` file locks | mutual exclusion across reclaim and release |
| `RpcAttachTakeover` | `maho-rpc` | one attach admission at a time |
| `ServerProtocol` | `maho-server` | no request is served before the handshake |
| `TaskLifecycle` | `maho-task` | a cancelled task is not revived by a message |
| `TeamCoordination` | `maho-team` | no stale notice is delivered; blockers must be completed |
| `ToolChildAdmission` | `maho-tool-child` | wake byte accounting, given unique wake ids |
| `UltraworkLoop` | `maho-ultrawork` | a context replay does not undo a compaction re-arm |
| `WorkflowGraph` | `maho-workflow` | a node starts only after its dependencies |
| `WorkpoolScheduler` | `maho-workflow` | results do not change after the aggregate is sent |

## Trace replay

The `tla-trace` feature of `maho-approval-gates` records every `force_required` call its tests make;
`ApprovalGatesTrace` replays them as steps of `ApprovalGates`. This covers the calls the tests make.
No other model is checked against recorded behaviour.

## Kani proofs (`#[cfg(kani)]`)

Every proof calls the shipped function.

| Crate | Proved |
| --- | --- |
| `maho-approval-gates` | `is_js_trim_char` is ECMAScript's set, for every `char` |
| `maho-gateway` | `next_hop` for every `u32` pair; `valid_id` for 4-byte ids with a path character and 3-byte safe ids |
| `maho-tool-child` | `proof_is_ordered` for every tick pair |
| `maho-rpc` | the abort grace bound for every `u64` and negative `i64` |
| `maho-server` | frame decoder: 2-byte round trip, empty, truncated and oversized frames |

## Reported by this work and not changed

- Provider tool results are emitted before `commitStep`: this is what upstream senpi does.
- A `deleted` blocker keeps blocking: `docs/cleanroom/specs/task-control.md` §4.3 requires every
  blocker that exists to be `completed`.
- A pending ultrawork directive survives a compaction: compaction can run between the input that armed
  it and the turn that delivers it, so clearing it there would lose the directive.
- The write-back of a plain isolation undoes its failures but is not atomic against a crash.
