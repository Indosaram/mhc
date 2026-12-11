//! Legacy component kill switches (`docs/cleanroom/specs/ulw-loop-and-continuation.md` §6).
//!
//! Scripts written for the OmO build pass `--maho-omo-disabled` and
//! `--omo-senpi-<component>-disabled`. They are registered here as hidden flags so the command
//! line still parses. The workflow components read their own aliases. Three names are the real
//! switches of their own extensions, which register them (hidden), so they are not registered here
//! again. Every other name is accepted and inert, with one notice per process saying so.

use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionHandler,
    ExtensionRuntime, FlagType, FlagValue,
};
use maho_ultrawork::switches::{
    GLOBAL_DISABLE_ENV, GLOBAL_DISABLE_FLAG, global_env_disables, workflow_layer_disabled,
};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// Component names of the OmO build; the flag is `omo-senpi-<name>-disabled`.
pub const LEGACY_COMPONENTS: [&str; 33] = [
    "config-startup",
    "model-profile",
    "bundled-skills",
    "skill-commands",
    "onboarding",
    "init-deep-advisor",
    "onboarding-scan",
    "side-panel",
    "telemetry",
    "ultrawork",
    "skill-pointers",
    "ulw-execute-continuation",
    "ulw-loop",
    "js-kernel-guard",
    "question-gates",
    "claim-receipt",
    "git-master",
    "fallback-architect",
    "comment-checker",
    "ast-grep",
    "builtin-mcps",
    "x-search",
    "computer-use",
    "feedback",
    "browser-bridge",
    "desktop-toolkit",
    "claude-code",
    "lsp",
    "task",
    "thread",
    "memory",
    "gateway",
    "config-watch",
];
/// The extra alias of the plan continuation's old name.
pub const START_WORK_COMPONENT: &str = "start-work-continuation";
/// Components whose legacy flag still turns something off in this build.
pub const EFFECTIVE_COMPONENTS: [&str; 6] = [
    "ultrawork",
    "ulw-loop",
    "ulw-execute-continuation",
    START_WORK_COMPONENT,
    "claim-receipt",
    "skill-pointers",
];
/// Legacy names another extension owns and registers itself: the init-deep advisor, the onboarding
/// tour and the fallback-architect hint. They are effective and never registered twice.
pub const OWNED_ELSEWHERE: [&str; 3] = [
    maho_context_files::advisor::DISABLE_FLAG,
    maho_onboarding::tour::text::DISABLE_FLAG,
    maho_model_select::fallback_architect::DISABLE_FLAG,
];
const LAYER: &str = "the ultrawork engine, ulw-loop and ulw-execute continuation, claim receipts and skill pointers";

pub fn legacy_flag(component: &str) -> String {
    format!("omo-senpi-{component}-disabled")
}

fn owned_elsewhere(flag: &str) -> bool {
    OWNED_ELSEWHERE.contains(&flag)
}

/// Every hidden flag this extension registers.
pub fn legacy_flags() -> Vec<String> {
    let mut flags = vec![GLOBAL_DISABLE_FLAG.to_owned()];
    flags.extend(
        LEGACY_COMPONENTS
            .iter()
            .map(|name| legacy_flag(name))
            .filter(|flag| !owned_elsewhere(flag)),
    );
    flags.push(legacy_flag(START_WORK_COMPONENT));
    flags
}

/// Whether `name` is one of the legacy switches, registered here or by its owner. They are all
/// booleans, which the argv parser needs to know before any extension loads.
pub fn is_legacy_flag(name: &str) -> bool {
    owned_elsewhere(name) || legacy_flags().iter().any(|flag| flag == name)
}

/// The inert legacy flags that are set to `true`.
pub fn inert_flags_set(runtime: &ExtensionRuntime) -> Vec<String> {
    LEGACY_COMPONENTS
        .iter()
        .filter(|name| !EFFECTIVE_COMPONENTS.contains(name))
        .map(|name| legacy_flag(name))
        .filter(|flag| !owned_elsewhere(flag))
        .filter(|flag| matches!(runtime.get_flag(flag), Some(FlagValue::Boolean(true))))
        .collect()
}

static NOTICED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

fn first_use(key: &str) -> bool {
    NOTICED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.to_owned())
}

fn notice(ctx: &ExtensionContext, message: &str) {
    match &ctx.logger {
        Some(logger) => logger.info(message, None),
        None => maho_ext_api::diagnostic(message),
    }
}

/// The notices due for this runtime, each at most once per process.
pub fn due_notices(runtime: &ExtensionRuntime) -> Vec<String> {
    let mut notices = Vec::new();
    for flag in inert_flags_set(runtime) {
        if first_use(&flag) {
            notices.push(format!(
                "--{flag} is accepted for compatibility but has no effect in this build."
            ));
        }
    }
    if workflow_layer_disabled(runtime) && first_use(GLOBAL_DISABLE_FLAG) {
        let source = if global_env_disables() {
            format!("{GLOBAL_DISABLE_ENV}=1")
        } else {
            format!("--{GLOBAL_DISABLE_FLAG}")
        };
        notices.push(format!("{source}: turned off {LAYER}. Core tools stay on."));
    }
    notices
}

/// Registers the legacy flags (factory `legacy-switches`, first in the MIT list).
#[derive(Clone, Copy, Debug, Default)]
pub struct LegacySwitches;

impl Extension for LegacySwitches {
    fn register(&self, api: &mut ExtensionApi) {
        for flag in legacy_flags() {
            api.register_flag_hidden(
                &flag,
                FlagType::Boolean {
                    default: Some(false),
                },
                None,
            );
        }
        let runtime = api.runtime.clone();
        let on_start: ExtensionHandler = Arc::new(move |_event, ctx| {
            let runtime = runtime.clone();
            Box::pin(async move {
                for message in due_notices(&runtime) {
                    notice(ctx, &message);
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::SessionStart, on_start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::{EventBus, ExtensionSessionProfile, LoadedExtension, SourceInfo};

    fn api() -> ExtensionApi {
        ExtensionApi::new(
            LoadedExtension::new(
                "<builtin:legacy-switches>",
                "/tmp".into(),
                SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        )
    }

    #[test]
    fn every_legacy_flag_is_registered_hidden_once() {
        let mut api = api();
        LegacySwitches.register(&mut api);
        let names: Vec<&str> = api
            .registered
            .flags
            .iter()
            .map(|flag| flag.name.as_str())
            .collect();
        assert_eq!(
            names.len(),
            LEGACY_COMPONENTS.len() + 2 - OWNED_ELSEWHERE.len()
        );
        assert!(names.contains(&"maho-omo-disabled"));
        assert!(names.contains(&"omo-senpi-lsp-disabled"));
        assert!(names.contains(&"omo-senpi-start-work-continuation-disabled"));
        assert!(api.registered.flags.iter().all(|flag| flag.hidden));
    }

    #[test]
    fn an_inert_flag_is_reported_once_and_effective_ones_never() {
        let mut api = api();
        LegacySwitches.register(&mut api);
        api.runtime
            .set_flag("omo-senpi-thread-disabled", FlagValue::Boolean(true));
        api.runtime
            .set_flag("omo-senpi-claim-receipt-disabled", FlagValue::Boolean(true));
        let first = due_notices(&api.runtime);
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("--omo-senpi-thread-disabled"));
        assert!(due_notices(&api.runtime).is_empty());
    }

    #[test]
    fn switches_owned_by_other_extensions_are_neither_registered_here_nor_called_inert() {
        // Given the legacy switches registered and all three owned switches set
        let mut api = api();
        LegacySwitches.register(&mut api);
        for flag in OWNED_ELSEWHERE {
            api.runtime.set_flag(flag, FlagValue::Boolean(true));
        }
        // When the registry and the notices are read
        let registered: Vec<&str> = api
            .registered
            .flags
            .iter()
            .map(|flag| flag.name.as_str())
            .collect();
        let notices = due_notices(&api.runtime);
        // Then none of them is registered twice and none is reported as having no effect
        for flag in OWNED_ELSEWHERE {
            assert!(!registered.contains(&flag), "{flag} registered twice");
            assert!(
                !notices.iter().any(|notice| notice.contains(flag)),
                "{flag} reported inert: {notices:?}"
            );
            assert!(is_legacy_flag(flag));
        }
        assert_eq!(
            OWNED_ELSEWHERE.map(str::to_owned),
            [
                legacy_flag("init-deep-advisor"),
                legacy_flag("onboarding"),
                legacy_flag("fallback-architect"),
            ]
        );
    }

    #[test]
    fn only_the_exact_value_one_switches_the_layer_off() {
        use maho_ultrawork::switches::global_env_value_disables;
        assert!(global_env_value_disables(Some("1")));
        assert!(!global_env_value_disables(Some("true")));
        assert!(!global_env_value_disables(None));
    }
}
