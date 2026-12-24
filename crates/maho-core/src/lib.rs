//! maho-core: port of senpi packages/coding-agent/src/core.
//!
//! Module map (one senpi source file per module, same names and order):
//!
//! todo 16 (this todo): brand, config, auth_storage, credential_accounts, credential_pool/,
//!   defaults, diagnostics, event_bus, exec, lockfile_policy, messages, nearest_parent_config,
//!   output_guard, paths, resolve_config_value, session_manager, session_resident_store,
//!   session_title_generator, settings_manager, text, trust_manager.
//! todo 17: model_runtime, model_resolver, model_registry, model_config, provider_composer,
//!   provider_api_key_auth, models_json_migration, auth_providers, auth_guidance, cache_stats,
//!   retry_fallback.
//! todo 19: dynamic_prompt, system_prompt, skills, skill_discovery, skill_invocation,
//!   prompt_templates, resource_loader, discovered_resource_scope, compaction, package_manager,
//!   keybindings.
//! todo 21 (remainder): agent_session, agent_session_runtime, agent_session_services, sdk,
//!   session_discovery, session_entry_materializer, session_write_reservation, session_log,
//!   session_record, session_export, session_summary, session_cwd, settings_shapes,
//!   settings_public_types, settings_overrides, terminal_settings, compaction_settings_access,
//!   compaction_settings_resolver, http_dispatcher, and the rest of the senpi core tree.

pub mod anthropic_legacy_sign_out;
pub mod auth_credential_values;
pub mod auth_guidance;
pub mod auth_providers;
pub mod auth_storage;
pub mod auth_store_load_error;
pub mod brand;
pub mod cache_stats;
pub mod cli;
pub mod compaction;
pub mod config;
pub mod config_reference_env;
pub mod config_reference_file;
pub mod config_reference_redaction;
pub mod config_reference_resolver;
pub mod credential_accounts;
pub mod credential_policy_schema;
pub mod credential_pool;
pub mod defaults;
pub mod diagnostics;
pub mod discovered_resource_scope;
pub mod dynamic_prompt;
pub mod event_bus;
pub mod exec;
pub mod execute_tool_on_host;
pub mod execution;
pub mod fast_model_pair;
pub mod frontmatter;
pub mod high_reasoning_warning;
pub mod host_restart_continuation;
pub mod install_salt;
pub mod kernel_process_identity;
pub mod keybindings;
pub mod lifecycle_event_sequencer;
pub mod linked_worktree_checkout;
pub mod lockfile_policy;
pub mod messages;
pub mod model_config;
pub mod model_config_schema;
pub mod model_not_ready_error;
pub mod model_reference_origins;
pub mod model_registry;
pub mod model_resolver;
pub mod model_runtime;
pub mod models_json_migration;
pub mod nearest_parent_config;
pub mod open_timing;
pub mod output_guard;
pub mod package_manager;
pub mod paths;
pub mod peer_delivery_hold;
pub mod permission_decision;
pub mod permission_mode;
pub mod prompt_size_inventory;
pub mod prompt_templates;
pub mod provider_api_key_auth;
pub mod provider_base_url_notice;
pub mod provider_base_url_override;
pub mod provider_composer;
pub mod provider_consent;
pub mod provider_notices;
pub mod queued_input_dispositions;
pub mod reasoning_baseline;
pub mod required_compaction_error;
pub mod resolve_config_value;
pub mod resource_loader;
pub mod retained_message_projection;
pub mod retained_message_safety;
pub mod retry_fallback;
pub mod retry_wait;
pub mod run_background_jobs;
pub mod runtime;
pub mod schedule;
pub mod session_manager;
pub mod session_resident_store;
pub mod session_title_generator;
pub mod settings_manager;
pub mod skill_discovery;
pub mod skill_invocation;
pub mod skill_source_cache;
#[cfg(test)]
#[path = "skill_stat_once_tests.rs"]
mod skill_stat_once_tests;
pub mod skills;
pub mod source_info;
pub mod structured_session_lane;
pub mod system_prompt;
pub mod text;
pub mod tool_child_host_calls;
pub mod tool_dispatch;
pub mod trust_manager;
pub mod utils;

pub mod agent_abort_provenance;
pub mod agent_session;
pub mod agent_session_runtime;
pub mod agent_session_services;
pub mod agent_settled_delivery;
pub mod assistant_error_redaction;
pub mod auth_provider_key_migration;
pub mod bash_command_segments;
pub mod changelog_source;
pub mod client_message_identity;
pub mod compaction_failure_text;
pub mod compaction_settings_access;
pub mod compaction_settings_resolver;
pub mod credential_recovery_revision;
pub mod cursor_exec_bridge;
pub mod cursor_exec_bridge_session;
pub mod cursor_history_admission;
pub mod edited_assistant_message;
pub mod edited_user_message;
pub mod engine_build_identity;
pub mod engine_paused;
pub mod engine_socket_flag;
pub mod engine_turn_hold;
pub mod engine_turn_hold_notices;
pub mod engine_turn_input;
pub mod engine_turn_limit;
pub mod engine_turn_release;
pub mod experimental;
pub mod export_html;
pub mod footer_data_provider;
pub mod foreign_session_holders;
pub mod generated_shim_banner;
pub mod held_inputs;
pub mod hidden_stdout_log;
pub mod http_dispatcher;
pub mod input_origin;
pub mod kill_guard;
pub mod lifecycle_session_binding;
pub mod manual_continue;
pub mod mcp_form_types;
pub mod mcp_grant_presentations;
pub mod mcp_mrtr_presentations;
pub mod models_store;
pub mod moved_session_cwd;
pub mod moved_sessions;
pub mod package_identity;
pub mod pending_input_journal;
pub mod pi_manifest;
pub mod project_trust;
pub mod prompt_cache_budget;
pub mod prompt_cache_prefix_request;
pub mod prompt_size_extension_names;
pub mod prompt_size_report;
pub mod prompt_size_startup;
pub mod provider_account_events;
pub mod provider_attribution;
pub mod provider_concurrency;
pub mod provider_display_names;
pub mod provider_failure;
pub mod provider_header_auth;
pub mod provider_origin;
pub mod provider_timeout_retry;
pub mod question_input;
pub mod queued_input_age;
pub mod remote_catalog_merge;
pub mod remote_catalog_provider;
pub mod repository_identity;
pub mod resolve_config_command;
pub mod resolved_paths_memo;
pub mod resume_target;
pub mod run_holds;
pub mod run_resume_turn;
pub mod runtime_credentials;
pub mod sdk;
pub mod security_notices;
pub mod sensitive_output;
pub mod served_credentials;
pub mod session_activity;
pub mod session_affinity_key;
pub mod session_archived;
pub mod session_call_keys;
pub mod session_closed;
pub mod session_control_actions;
pub mod session_cwd;
pub mod session_discovery;
pub mod session_entry_file;
pub mod session_entry_materializer;
pub mod session_export;
pub mod session_file_call_keys;
pub mod session_file_identity;
pub mod session_file_replace;
pub mod session_header_cwd;
pub mod session_history_reduce;
pub mod session_holder_records;
pub mod session_holders;
pub mod session_import;
pub mod session_lifecycle;
pub mod session_lifecycle_reducer;
pub mod session_lifecycle_types;
pub mod session_loaded_tail;
pub mod session_log;
pub mod session_move;
pub mod session_record;
pub mod session_recovery_identity;
pub mod session_relocation;
pub mod session_settled;
pub mod session_sidecar_store;
pub mod session_spawn_attestation;
pub mod session_spawned_by;
pub mod session_store;
pub mod session_summary;
pub mod session_summary_cache;
pub mod session_summary_lru;
pub mod session_thinking_memory;
pub mod session_transcript_file;
pub mod session_transcript_flows;
pub mod session_transcript_journal;
pub mod session_work_barrier;
pub mod session_write_fence;
pub mod session_write_recovery;
pub mod session_write_reservation;
pub mod session_writer_claims;
pub mod settings_diagnostics;
pub mod settings_overrides;
pub mod settings_public_types;
pub mod settings_shapes;
pub mod settings_snapshot;
pub mod settings_state;
pub mod share;
pub mod shared_host_policy;
pub mod shared_session_stores;
pub mod skill_access;
pub mod slash_commands;
pub mod stall_warning;
pub mod startup_branch_join;
pub mod stop_resume_directive;
pub mod subscription_limits;
pub mod system_proxy;
pub mod telemetry;
pub mod terminal_settings;
pub mod thinking_levels;
pub mod timings;
pub mod tool_call_display_name;
pub mod tool_info;
pub mod trust_requiring_resources;
pub mod trust_store_writers;
pub mod turn_conflict;
pub mod turn_origin;
pub mod turn_retry_eligibility;
pub mod usage_totals;
pub mod user_text_blocks;

// sync-5152 ledger lane (maho-core at-pin parity).
pub mod agent_busy_error;
pub mod agent_run_continuation;
pub mod anthropic_oauth_migration;
pub mod assistant_usage_scope;
pub mod bootstrap_crash_listeners;
pub mod browser_engine;
pub mod compaction_reply_language;
pub mod context_files;
pub mod continue_from_leaf;
pub mod crash_log;
pub mod credential_account_order;
pub mod environment_context;
pub mod event_loop_slicer;
pub mod extension_handler_stall_report;
pub mod image_elision_placeholder;
pub mod log_file_rotation;
pub mod memory_report;
pub mod message_path_resolution;
pub mod model_change_origin;
pub mod model_config_thinking_schema;
pub mod model_discovery_url;
pub mod model_switch_auth_error;
pub mod pending_input;
pub mod pending_input_mutations;
pub mod pending_input_projection;
pub mod pending_input_public;
pub mod pending_input_session;
pub mod pending_input_session_port;
pub mod pending_input_store;
pub mod pending_input_types;
pub mod process_crash_record;
pub mod process_footprint;
#[cfg(test)]
mod prompt_templates_cases;
pub mod provider_default_selection;
pub mod provider_rejected_images;
pub mod reload_veto;
pub mod reply_language_reading;
pub mod reply_language_request;
pub mod reserved_keywords;
pub mod session_brief;
pub mod session_extension_flags;
pub mod session_failure_report;
pub mod session_hold_errors;
pub mod session_rebind;
pub mod session_resident_store_size;
pub mod session_summary_index;
pub mod session_summary_index_file;
pub mod session_title_reasoning;
pub mod settings_retired_keys;
pub mod skills_prompt;
pub mod stale_extension_containment;
pub mod startup_model_pick;
pub mod tool_result_user_words;
pub mod turn_deadline;
pub mod unknown_command;
pub mod user_language;
pub mod user_prose;
pub mod verify_api_key;
pub mod virtual_models;

pub use auth_storage::{AuthStorage, CredentialKind, ReadOnlyAuthStorage, read_stored_credential};
pub use brand::{BRAND_ENV_VAR, BrandProfile, brand_profile, env_value, parse_brand_profile};
pub use config::{
    app_command, app_name, app_title, config_dir_name, get_agent_dir, get_sessions_dir,
};
pub use credential_accounts::{
    CredentialAccountSource, CredentialAccountSummary, get_credential_accounts,
    pin_credential_account, remove_credential_account, rename_credential_account,
};
pub use credential_pool::state_store::{
    CredentialSlotRepository, CredentialSlotState, SlotHealth, slot_health,
};
pub use defaults::{DEFAULT_THINKING_LEVEL, THINKING_LEVEL_OPTIONS};
pub use event_bus::{EXTENSION_RPC_EVENT_CHANNEL, EventBus};
pub use messages::{
    BRANCH_SUMMARY_PREFIX, BRANCH_SUMMARY_SUFFIX, COMPACTION_SUMMARY_PREFIX,
    COMPACTION_SUMMARY_SUFFIX, convert_to_llm, convert_to_llm_for_transport, elide_old_images,
};
pub use models_json_migration::unique_backup_path;
pub use prompt_templates::{
    LoadPromptTemplatesOptions, PromptTemplate, PromptTemplateExpansion, expand_prompt_template,
    expand_prompt_template_with_metadata, load_prompt_templates, parse_command_args,
    substitute_args,
};
pub use provider_account_events::{
    ProviderAccountEvent, ProviderAccountEvents, emit_provider_account_failover,
    emit_provider_accounts_changed, provider_account_events, subscribe_provider_account_events,
};
pub use resolve_config_value::{
    clear_config_value_cache, is_command_config_value, resolve_config_value,
    resolve_config_value_or_throw, resolve_headers_or_throw,
};
pub use session_manager::{
    CURRENT_SESSION_VERSION, NewSessionOptions, SessionContext, SessionManager, SessionTreeNode,
    UsageTotals, assert_valid_session_id, build_context_entries, build_session_context,
    build_session_path, find_most_recent_session, get_default_session_dir, load_entries_from_file,
    migrate_session_entries, parse_session_entries, serialize_entry,
};
pub use session_resident_store::{
    RESIDENT_STRING_PREFIX, ResidentStoreStats, ResidentStringStore, ResidentStringStoreOptions,
};
pub use session_title_generator::{
    humanize_provider_error, parse_session_title, should_skip_session_title,
};
pub use settings_manager::{Settings, SettingsManager, SettingsScope, parse_settings_json};
pub use skill_discovery::{
    SkillDiscoveryMode, collect_auto_skill_entries, collect_skill_entries,
    read_skill_markdown_source,
};
pub use skill_invocation::{
    MAX_SKILL_EXPANSIONS_PER_PROMPT, MAX_SKILL_INVOCATION_TOKENS_PER_PROMPT, ParsedSkillBlock,
    ParsedSkillBlockSkill, SkillInvocationPromptSkill, SkillInvocationSyntax, SkillInvocationToken,
    format_skill_invocation_prompt, parse_skill_block, parse_skill_invocation_tokens,
    remove_skill_invocation_tokens,
};
pub use skills::{
    FileReadTool, LoadSkillsFromDirOptions, LoadSkillsOptions, LoadSkillsResult,
    MAX_DESCRIPTION_LENGTH, MAX_NAME_LENGTH, Skill, format_skills_for_prompt, load_skill_from_file,
    load_skills, load_skills_from_dir, validate_description, validate_name,
};
pub use source_info::{
    SourceInfo, SourceOrigin, SourceScope, SyntheticSourceInfoOptions, create_source_info,
    create_synthetic_source_info,
};
pub use system_prompt::{
    BuildSystemPromptOptions, ContextFile, build_system_prompt, get_eval_only_grep_guideline,
};
pub use trust_manager::{ProjectTrustDecision, ProjectTrustStore, ProjectTrustUpdate};

/// Test-only helpers shared by maho-core's unit tests.
#[cfg(test)]
pub(crate) mod test_support {
    /// A temp root created outside the real HOME so the ancestor walks that read project
    /// context files, the nearest parent config dir and project trust never escape into the
    /// developer's home directory. `tempfile`'s default honours `TMPDIR`, which a verification
    /// harness may point inside HOME; anchoring on `/tmp` keeps every ancestor marker-free.
    /// On Windows the default temp dir is `%LOCALAPPDATA%\Temp`, itself inside `%USERPROFILE%`,
    /// so the root moves to `%SystemRoot%\Temp` instead.
    pub(crate) fn isolated_tempdir() -> tempfile::TempDir {
        let mut builder = tempfile::Builder::new();
        builder.prefix("maho-core-isolated-");
        let root = isolated_temp_root();
        builder
            .tempdir_in(root)
            .expect("isolated temp root outside HOME")
    }

    /// A directory that is writable and provably outside the user's home directory.
    fn isolated_temp_root() -> std::path::PathBuf {
        let outside_home = |candidate: std::path::PathBuf| -> Option<std::path::PathBuf> {
            if !candidate.is_dir() {
                return None;
            }
            let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
            let home = std::path::PathBuf::from(home);
            let candidate = candidate.canonicalize().ok()?;
            let home = home.canonicalize().ok()?;
            (!candidate.starts_with(&home)).then_some(candidate)
        };
        if let Some(root) = std::env::var_os("SystemRoot")
            .map(|root| std::path::PathBuf::from(root).join("Temp"))
            .and_then(outside_home)
        {
            return root;
        }
        outside_home(std::path::PathBuf::from("/tmp"))
            .or_else(|| outside_home(std::env::temp_dir()))
            .unwrap_or_else(std::env::temp_dir)
    }
}

pub mod extensions;
pub mod external_admission;
pub mod file_lock;
pub mod interrupted_tool_result;
pub mod itemized_send;
pub mod lifecycle_attention;
pub mod lifecycle_children;
pub mod lifecycle_delivery;
pub mod lifecycle_edit_leaf;
pub mod lifecycle_goal;
pub mod lifecycle_history;
pub mod lifecycle_human_input;
pub mod lifecycle_json_int;
pub mod lifecycle_ledger;
pub mod lifecycle_record;
pub mod lifecycle_runtime_facts;
pub mod lifecycle_stop;
pub mod lifecycle_wait_items;
pub mod transcript_write_failures;
pub mod work_custody_record;
pub mod work_obligations;
