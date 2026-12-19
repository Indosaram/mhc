//! Delegated subagent tasks for mhc (MIT; see `PROVENANCE.md`).
//!
//! The task model follows the MIT oh-my-pi task tool: named agents (bundled `task`, `scout`, the
//! read-only `explore`, `librarian`, `plan-consultant`, `plan-reviewer` and the ulw-loop
//! `gate-reviewer`, markdown files with YAML
//! frontmatter, the `agents` config section), built-in and configured categories, unique task ids, a
//! concurrency limit, foreground and background runs whose results come back as a `<task-result>`
//! envelope, and follow-up runs that continue a task in its own session. Children run as
//! non-interactive `mhc -p` processes ([`runner::ProcessRunner`]); models come from
//! `maho_model_select::resolve_delegate_model` over the `categories`/`agents` configuration
//! (`maho-config`). Workspace isolation and team/pane presentation are traits
//! ([`isolation::WorkspaceIsolation`], [`isolation::TaskObserver`]) implemented elsewhere; post-run
//! checks plug in through `maho_lsp::hooks`. [`control`] adds `task_send`, the full
//! `task_cancel` contract and `/task-kill` (`docs/cleanroom/specs/task-control.md`).
pub mod activity;
pub mod agents;
pub mod child_model_scope;
pub mod control;
pub mod credentials;
pub mod eval_handles;
pub mod extension;
pub mod ids;
pub mod isolation;
pub(crate) mod limits;
pub mod manager;
pub mod models;
pub mod progress;
pub mod record;
pub mod render;
pub mod rpc;
pub mod runner;
pub mod settings;
pub mod skills;
pub mod steering;
pub mod summary;
pub mod transport;
pub mod usage;
pub mod usage_hint;
pub mod warnings;

pub use agents::{AgentDefinition, AgentSource, Discovery, bundled_agents, discover};
pub use child_model_scope::{
    ChildModelScopeEmptyError, ChildModelScopeUnknownError, child_model_scope,
};
pub use control::{Caller, GatewaySteer, Outcome, SteerChannel};
pub use credentials::CredentialFailure;
pub use eval_handles::TaskEvalHandles;
pub use extension::{
    AddonCommand, AddonHandler, AddonRpcHandler, AddonRpcMethod, AddonTool, HoldChange,
    KILL_COMMAND, Notifier, RpcEmitter, TASK_FLAG, TOOL_NAMES, TaskAddon, TaskExtension, TaskScope,
};
pub use isolation::{IsolatedWorkspace, IsolationOverrides, TaskObserver, WorkspaceIsolation};
pub use manager::{
    AllowedProvidersSource, AvailableModelsSource, ChangeListener, PermissionSource,
    RecordListener, SpawnRequest, TaskManager, TaskManagerOptions, TaskOptions,
    unique_listener_key,
};
pub use models::{FallbackPlan, ModelChoice, ModelContext, ModelRequest, choose_model};
pub use record::{OwnerKind, PendingMessage, StateDir, TaskRecord, TaskStatus};
pub use runner::{CancelToken, ProcessRunner, RunOutcome, RunSpec, TaskRunner};
pub use settings::{Lineage, PARENT_SESSION_ENV, SpawnedBy, TaskSettings, current_spawned_by};
pub use summary::{format_duration, format_result, format_result_envelope, status_line, task_row};
pub use transport::{
    ChildCompletion, CompletionCapOptions, DEFAULT_COMPLETION_BATCH_LIMIT,
    DEFAULT_COMPLETION_TRANSPORT_LIMIT, MAX_COMPLETION_BATCH_LIMIT, MAX_COMPLETION_TRANSPORT_LIMIT,
    MIN_COMPLETION_BATCH_LIMIT, MIN_COMPLETION_TRANSPORT_LIMIT, SettledDelivery, WakeBatchOptions,
    WakeBatchResult, WakeOverflowManifest, bind_settled_batcher, build_capped_result_envelope,
    build_wake_batch, cap_completion_response, count_utf16_code_units, deliver_batch,
    deliver_settled, read_overflow_manifest, slice_utf16_bounded,
};
