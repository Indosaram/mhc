use maho_ai::types::Message;
use serde_json::{Map, Value};

pub const ANTHROPIC_SUBSCRIPTION_COMPACT_ENTRY_TYPE: &str = "claude-sdk-oauth-compact";
pub const ANTHROPIC_SUBSCRIPTION_COMPACT_BOUNDARY_DIAGNOSTIC: &str =
    "claude_sdk_oauth_compact_boundary";
pub const SDK_NATIVE_LANE_REJECTION_REASON: &str =
    "the Claude Agent SDK owns compaction for this session";
pub const COMPACT_BOUNDARY_SCHEMA: &str = "senpi.claude-sdk-oauth.compact-boundary.v1";

pub fn is_sdk_native_compaction_lane(
    provider: Option<&str>,
    resume_mode: Option<&str>,
    compaction_owner: Option<&str>,
) -> bool {
    provider == Some("anthropic-subscription")
        && compaction_owner == Some("sdk")
        && resume_mode != Some("off")
}
#[derive(Clone, Debug, Default)]
pub struct CompactionLanePolicy {
    _private: (),
}
impl CompactionLanePolicy {
    pub fn disables_senpi_compaction<E>(
        &mut self,
        cwd: &str,
        provider: Option<&str>,
        compaction_model: Option<&str>,
        mut load: impl FnMut(&str) -> Result<(Option<String>, Option<String>), E>,
    ) -> bool {
        if provider != Some("anthropic-subscription")
            || compaction_model.is_some_and(|m| !m.is_empty())
        {
            return false;
        }
        match load(cwd) {
            Ok((resume_mode, owner)) => {
                is_sdk_native_compaction_lane(provider, resume_mode.as_deref(), owner.as_deref())
            }
            Err(_) => false,
        }
    }
    pub fn owns_compaction<E>(
        &mut self,
        cwd: &str,
        provider: Option<&str>,
        compaction_model: Option<&str>,
        reason: &str,
        load: impl FnMut(&str) -> Result<(Option<String>, Option<String>), E>,
    ) -> bool {
        if reason == "manual" {
            return true;
        }
        if !self.disables_senpi_compaction(cwd, provider, compaction_model, load) {
            return true;
        }
        false
    }
}
/// The anthropic-subscription settings blocks of one settings scope: the only keys
/// `maho_ext_anthropic_subscription::settings::load` reads, so loading from them equals loading
/// from the whole scope without cloning it.
fn provider_blocks(settings: &maho_core::settings_manager::Settings) -> Value {
    Value::Object(
        ["anthropicSubscriptionProvider", "claudeSdkOauthProvider"]
            .into_iter()
            .filter_map(|key| {
                settings
                    .get(key)
                    .map(|value| (key.to_owned(), value.clone()))
            })
            .collect(),
    )
}

/// Prefix of every environment variable `maho_ext_anthropic_subscription::settings::load` reads.
const PROVIDER_ENV_PREFIX: &str = "SENPI_CLAUDE_SDK_OAUTH_";

/// The resolved provider settings, with the environment read live on every call (only the
/// settings files are cached by the snapshot).
fn provider_settings(
    snapshot: &maho_core::settings_snapshot::SettingsSnapshot,
) -> maho_ext_anthropic_subscription::settings::ProviderSettings {
    let environment: std::collections::BTreeMap<String, String> = maho_support::utf8_env()
        .into_iter()
        .filter(|(name, _)| name.starts_with(PROVIDER_ENV_PREFIX))
        .collect();
    maho_ext_anthropic_subscription::settings::load(
        &provider_blocks(snapshot.get_global()),
        &provider_blocks(snapshot.get_project()),
        &environment,
    )
}

/// The settings `SettingsManager::create` would load for the session cwd.
// PERF-DIVERGENCE(packages/coding-agent/src/core/settings-manager.ts): the lane checks run on
// every MessageEnd, TurnEnd, AgentEnd, Context and BeforeAgentStart of an anthropic-subscription
// session; they reuse the stamp-cached load instead of reading and parsing the settings each time.
fn lane_settings(
    context: &maho_ext_api::ExtensionContext,
    cwd: &str,
) -> std::sync::Arc<maho_core::settings_snapshot::SettingsSnapshot> {
    maho_core::settings_snapshot::load_settings_snapshot(
        cwd,
        &context.agent_dir.to_string_lossy(),
        &maho_core::config::home_dir(),
        (context.is_project_trusted_fn)(),
    )
}

fn is_lane_provider(provider: Option<&str>) -> bool {
    provider
        == Some(
            maho_ext_anthropic_subscription::account_management::ANTHROPIC_SUBSCRIPTION_PROVIDER_ID,
        )
}

fn disables_with(
    policy: &std::sync::Mutex<CompactionLanePolicy>,
    cwd: &str,
    provider: Option<&str>,
    snapshot: &maho_core::settings_snapshot::SettingsSnapshot,
) -> bool {
    let compaction_model = snapshot
        .get()
        .get("compaction")
        .and_then(|compaction| compaction.get("model"))
        .and_then(Value::as_str);
    policy
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .disables_senpi_compaction(cwd, provider, compaction_model, |_| {
            if let Some(error) = snapshot
                .global_settings_load_error()
                .or(snapshot.project_settings_load_error())
            {
                return Err(error.to_owned());
            }
            let settings = provider_settings(snapshot);
            Ok((
                settings
                    .values
                    .get("resumeMode")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                settings
                    .values
                    .get("compactionOwner")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ))
        })
}

fn append_only_with(snapshot: &maho_core::settings_snapshot::SettingsSnapshot) -> bool {
    if snapshot.global_settings_load_error().is_some()
        || snapshot.project_settings_load_error().is_some()
    {
        return false;
    }
    provider_settings(snapshot)
        .values
        .get("resumeMode")
        .and_then(Value::as_str)
        != Some("off")
}

/// Live `lanePolicy.disablesSenpiCompaction(ctx)`: reads the configured `compaction.model`
/// override and the resolved `claudeSdkOauthProvider.resumeMode` from senpi's settings files.
/// Settings are only touched when the active model belongs to the lane.
///
/// senpi#2848: the lane settings belong to the session cwd; a missing or relative one is an error, never hidden as
/// an unreadable settings file (which would fail open to senpi's compaction).
pub fn live_disables_senpi_compaction(
    policy: &std::sync::Mutex<CompactionLanePolicy>,
    context: &maho_ext_api::ExtensionContext,
) -> Result<bool, maho_ext_api::ExtensionFailure> {
    let provider = context.model.as_ref().map(|model| model.provider.as_str());
    if !is_lane_provider(provider) {
        return Ok(false);
    }
    let cwd = require_session_cwd(context)?;
    Ok(disables_with(
        policy,
        &cwd,
        provider,
        &lane_settings(context, &cwd),
    ))
}

/// The error `live_disables_senpi_compaction` would return, without reading any settings: a
/// lane session whose cwd is missing or relative. A caller that would discard a successful
/// result anyway checks only this.
pub fn live_lane_session_cwd_check(
    context: &maho_ext_api::ExtensionContext,
) -> Result<(), maho_ext_api::ExtensionFailure> {
    if is_lane_provider(context.model.as_ref().map(|model| model.provider.as_str())) {
        require_session_cwd(context)?;
    }
    Ok(())
}

/// lane-policy.ts `readProviderSettings`: `requireAnthropicSubscriptionCwd(cwd)` before any settings read.
fn require_session_cwd(
    context: &maho_ext_api::ExtensionContext,
) -> Result<String, maho_ext_api::ExtensionFailure> {
    maho_ext_anthropic_subscription::session_cwd::require_anthropic_subscription_cwd(Some(
        &context.cwd,
    ))
    .map(|cwd| cwd.to_string_lossy().into_owned())
    .map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))
}

/// `(live_disables_senpi_compaction, has append-only transcript)` from one settings load. The
/// transcript is append-only on the lane unless `resumeMode` resolves to `off`; an unreadable
/// settings file counts as not append-only.
pub fn live_context_lane_flags(
    policy: &std::sync::Mutex<CompactionLanePolicy>,
    context: &maho_ext_api::ExtensionContext,
) -> Result<(bool, bool), maho_ext_api::ExtensionFailure> {
    let provider = context.model.as_ref().map(|model| model.provider.as_str());
    if !is_lane_provider(provider) {
        return Ok((false, false));
    }
    let cwd = require_session_cwd(context)?;
    let snapshot = lane_settings(context, &cwd);
    Ok((
        disables_with(policy, &cwd, provider, &snapshot),
        append_only_with(&snapshot),
    ))
}
pub const COLD_SEED_OVERFLOW_DIAGNOSTIC: &str = "claude_sdk_oauth_cold_seed_overflow";

/// senpi `isColdSeedOverflowMessage`: an assistant message carrying the cold-seed overflow diagnostic.
pub fn is_cold_seed_overflow_message(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
        && message
            .get("diagnostics")
            .and_then(Value::as_array)
            .is_some_and(|diagnostics| {
                diagnostics.iter().any(|d| {
                    d.get("type").and_then(Value::as_str) == Some(COLD_SEED_OVERFLOW_DIAGNOSTIC)
                })
            })
}

/// senpi `lastTurnIsColdSeedOverflow`: only the newest assistant since the latest compaction counts.
/// `branch` holds raw session entries (`type`, `message`).
pub fn last_turn_is_cold_seed_overflow(branch: &[Value]) -> bool {
    for entry in branch.iter().rev() {
        match entry.get("type").and_then(Value::as_str) {
            Some("compaction") => return false,
            Some("message")
                if entry
                    .get("message")
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant") =>
            {
                return entry
                    .get("message")
                    .is_some_and(is_cold_seed_overflow_message);
            }
            _ => {}
        }
    }
    false
}

/// Live `lanePolicy.ownsCompaction(ctx, reason)`: manual requests stay senpi-owned on every lane;
/// overflow is senpi's only when the newest turn is a failed cold-seed.
pub fn live_owns_compaction(
    policy: &std::sync::Mutex<CompactionLanePolicy>,
    context: &maho_ext_api::ExtensionContext,
    reason: maho_ext_api::CompactionReason,
) -> Result<bool, maho_ext_api::ExtensionFailure> {
    if reason == maho_ext_api::CompactionReason::Manual
        || !live_disables_senpi_compaction(policy, context)?
    {
        return Ok(true);
    }
    Ok(reason == maho_ext_api::CompactionReason::Overflow && {
        let branch: Vec<Value> = context
            .session_manager
            .get_branch()
            .into_iter()
            .map(|entry| {
                let mut value = entry.data;
                value["type"] = Value::String(entry.kind);
                value
            })
            .collect();
        last_turn_is_cold_seed_overflow(&branch)
    })
}
#[derive(Clone, Debug, PartialEq)]
pub struct CompactBoundaryEntry {
    pub schema: &'static str,
    pub sdk_session_id: String,
    pub uuid: String,
    pub compact_metadata: Map<String, Value>,
}
pub fn parse_compact_boundary_message(value: &Value) -> Option<CompactBoundaryEntry> {
    let record = value.as_object()?;
    if record.get("type")?.as_str()? != "system"
        || record.get("subtype")?.as_str()? != "compact_boundary"
    {
        return None;
    }
    Some(CompactBoundaryEntry {
        schema: COMPACT_BOUNDARY_SCHEMA,
        sdk_session_id: record.get("session_id")?.as_str()?.into(),
        uuid: record.get("uuid")?.as_str()?.into(),
        compact_metadata: record.get("compact_metadata")?.as_object()?.clone(),
    })
}
pub fn collect_compact_boundary_entries(message: &Message) -> Vec<CompactBoundaryEntry> {
    let Message::Assistant(assistant) = message else {
        return Vec::new();
    };
    assistant
        .diagnostics
        .iter()
        .flatten()
        .filter(|d| d.kind == ANTHROPIC_SUBSCRIPTION_COMPACT_BOUNDARY_DIAGNOSTIC)
        .filter_map(|d| {
            d.details
                .as_ref()
                .and_then(|details| parse_compact_boundary_message(&Value::Object(details.clone())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_ownership_is_explicit_and_resume_mode_can_disable_it() {
        assert!(is_sdk_native_compaction_lane(
            Some("anthropic-subscription"),
            Some("auto"),
            Some("sdk")
        ));
        assert!(!is_sdk_native_compaction_lane(
            Some("anthropic-subscription"),
            Some("auto"),
            None
        ));
        assert!(!is_sdk_native_compaction_lane(
            Some("anthropic-subscription"),
            Some("off"),
            Some("sdk")
        ));
        assert!(!is_sdk_native_compaction_lane(
            Some("openai"),
            Some("auto"),
            Some("sdk")
        ));
    }

    #[test]
    fn overflow_ownership_requires_an_unsettled_cold_seed_overflow() {
        use serde_json::json;
        let failed = json!({"type":"message","message":{"role":"assistant","diagnostics":[{"type":COLD_SEED_OVERFLOW_DIAGNOSTIC}]}});
        let plain = json!({"type":"message","message":{"role":"assistant"}});
        let user = json!({"type":"message","message":{"role":"user"}});
        let compaction = json!({"type":"compaction"});
        assert!(last_turn_is_cold_seed_overflow(&[
            plain.clone(),
            failed.clone(),
            user.clone()
        ]));
        assert!(!last_turn_is_cold_seed_overflow(&[
            failed.clone(),
            plain.clone()
        ]));
        assert!(!last_turn_is_cold_seed_overflow(&[
            failed.clone(),
            compaction
        ]));
        assert!(!last_turn_is_cold_seed_overflow(&[]));
        assert!(!is_cold_seed_overflow_message(
            &json!({"role":"user","diagnostics":[{"type":COLD_SEED_OVERFLOW_DIAGNOSTIC}]})
        ));
    }

    #[test]
    fn provider_blocks_load_like_the_whole_scope() {
        use serde_json::json;
        let scopes = [
            json!({}),
            json!({"theme":"dark","anthropicSubscriptionProvider":{"resumeMode":"off","compactionOwner":"sdk"}}),
            json!({"anthropicSubscriptionProvider":null,"claudeSdkOauthProvider":{"resumeMode":"auto","systemPromptMode":"full"}}),
            json!({"claudeSdkOauthProvider":{"resumeMode":"bad"},"compaction":{"model":"x"}}),
        ];
        let environments: [std::collections::BTreeMap<String, String>; 2] = [
            Default::default(),
            [("SENPI_CLAUDE_SDK_OAUTH_RESUME".into(), "off".into())].into(),
        ];
        for global in &scopes {
            for project in &scopes {
                for environment in &environments {
                    let whole = maho_ext_anthropic_subscription::settings::load(
                        global,
                        project,
                        environment,
                    );
                    let blocks = maho_ext_anthropic_subscription::settings::load(
                        &provider_blocks(global.as_object().expect("object")),
                        &provider_blocks(project.as_object().expect("object")),
                        environment,
                    );
                    assert_eq!(whole.values, blocks.values);
                    assert_eq!(whole.prompt_mode_from_env, blocks.prompt_mode_from_env);
                    assert_eq!(whole.resume_mode_source, blocks.resume_mode_source);
                }
            }
        }
    }

    #[test]
    fn settings_are_reloaded_and_manual_ownership_is_preserved() {
        let mut policy = CompactionLanePolicy::default();
        let mut loads = 0;
        for _ in 0..2 {
            assert!(policy.disables_senpi_compaction(
                "/repo",
                Some("anthropic-subscription"),
                None,
                |_| {
                    loads += 1;
                    Ok::<_, ()>((Some("auto".into()), Some("sdk".into())))
                }
            ));
        }
        assert_eq!(loads, 2);
        assert!(policy.owns_compaction(
            "/repo",
            Some("anthropic-subscription"),
            None,
            "manual",
            |_| -> Result<(Option<String>, Option<String>), ()> {
                panic!("manual ownership must not read settings")
            }
        ));
        assert!(!policy.owns_compaction(
            "/repo",
            Some("anthropic-subscription"),
            None,
            "threshold",
            |_| { Ok::<_, ()>((Some("auto".into()), Some("sdk".into()))) }
        ));
    }
}
