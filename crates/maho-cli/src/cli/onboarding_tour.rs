//! The in-session onboarding tour from `maho-onboarding` (spec
//! `docs/cleanroom/specs/profile-config-onboarding.md` §4), mounted as `<builtin:onboarding>`:
//! `--onboard`, the welcome line, the first-prompt context, the `onboarding_*` tools and the
//! `omo.onboarding.*` RPCs. This module supplies what the tour crate leaves to the application:
//! the long-term memory writer, the registry-backed model, secret redaction, process liveness,
//! and the paths of this install.

use maho_ext_api::{EventKind, EventResult, Extension, ExtensionApi, ExtensionHandler};
use maho_memory::engine_session::{Engine, RegistryModel};
use maho_memory::facts_extraction::{FactsExtractionRecord, FactsPersonReference};
use maho_memory::facts_lane::TextModel as _;
use maho_memory::write_guard;
use maho_onboarding::tour::{
    ApplyOutcome, FactApplier, FactRecord, HistorySettings, ModelFuture, ModelSource, ProcessProbe,
    ScanOptions, TourExtension, TourModel, TourSettings, UnderstandLimits, default_homes,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// The action named in a refusal of the apply tool.
const APPLY_ACTION: &str = "onboarding_memory_apply";

/// The memory role of each started session: `true` when it may not write memory. Recorded at
/// session start from the effective session context (which already folds in a recorded policy or
/// denying binding), so the shared applier can tell sessions apart.
#[derive(Default)]
struct SessionRoles {
    denied: Mutex<HashMap<String, bool>>,
    /// The started sessions that run without the memory engine (`--no-memory`, or the settings
    /// denylist).
    memory_off: Mutex<HashSet<String>>,
}

impl SessionRoles {
    fn record(&self, session_id: &str, memory_denied: bool) {
        let mut roles = self.denied.lock().unwrap_or_else(PoisonError::into_inner);
        let denied = roles.entry(session_id.to_owned()).or_insert(memory_denied);
        // A restriction is never lifted for the same session.
        *denied |= memory_denied;
    }

    fn record_memory_off(&self, session_id: &str, off: bool) {
        let mut sessions = self
            .memory_off
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if off {
            sessions.insert(session_id.to_owned());
        } else {
            sessions.remove(session_id);
        }
    }

    fn memory_off(&self, session_id: &str) -> bool {
        self.memory_off
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(session_id)
    }

    /// `Ok` only for a session known to allow memory writes; an unknown session fails closed.
    fn write_gate(&self, session_id: &str) -> Result<(), String> {
        let roles = self.denied.lock().unwrap_or_else(PoisonError::into_inner);
        match roles.get(session_id) {
            Some(false) => Ok(()),
            Some(true) => Err(write_guard::refusal_text(APPLY_ACTION)),
            None => Err(format!(
                "{APPLY_ACTION} is refused: the memory role of session {session_id} is not known \
                 (it has not started here)"
            )),
        }
    }
}

/// Writes chosen facts through the memory engine's facts lane, for sessions that may write memory.
struct MemoryFacts {
    roles: Arc<SessionRoles>,
}

impl FactApplier for MemoryFacts {
    fn apply(
        &self,
        session_id: &str,
        cwd: &Path,
        facts: &[FactRecord],
    ) -> Result<ApplyOutcome, String> {
        self.roles.write_gate(session_id)?;
        if self.roles.memory_off(session_id) {
            return Ok(ApplyOutcome::MemoryOff);
        }
        let view = maho_memory::engine::load_engine_view(cwd, &maho_config::process_env());
        if view.pointer("/memory/enabled").and_then(Value::as_bool) == Some(false) {
            return Ok(ApplyOutcome::MemoryOff);
        }
        let Some((store, config)) = Engine::new(cwd, &view).store_for(session_id) else {
            return Ok(ApplyOutcome::MemoryOff);
        };
        let records: Vec<FactsExtractionRecord> = facts
            .iter()
            .map(|fact| match &fact.about {
                None => FactsExtractionRecord::Project {
                    text: fact.text.clone(),
                    date: fact.date.clone(),
                    receipt: None,
                },
                Some(name) => FactsExtractionRecord::Person {
                    person: FactsPersonReference {
                        name: name.clone(),
                        aliases: Vec::new(),
                    },
                    text: fact.text.clone(),
                    date: fact.date.clone(),
                    receipt: None,
                },
            })
            .collect();
        let applied =
            maho_memory::facts_lane::apply_chosen_records(&store, &config, session_id, &records)?;
        Ok(match applied.sha {
            Some(sha) => ApplyOutcome::Committed {
                sha,
                affected_paths: applied.affected_paths,
            },
            None => ApplyOutcome::NotWritten {
                outcome: "no_facts".to_owned(),
                affected_paths: applied.affected_paths,
            },
        })
    }
}

/// The memory engine's registry-backed text model.
struct RegistryTextModel(RegistryModel);

impl TourModel for RegistryTextModel {
    fn complete(&self, system: String, user: String) -> ModelFuture {
        self.0.complete(system, user)
    }
}

struct RegistryModels;

impl ModelSource for RegistryModels {
    fn resolve(
        &self,
        registry: Arc<dyn maho_ext_api::ModelRegistry>,
        model: &str,
        cwd: &Path,
    ) -> Result<Arc<dyn TourModel>, String> {
        let Some((provider, id)) = model.split_once('/') else {
            return Err(format!("{model} is not provider/model."));
        };
        let Some(found) = registry.find(provider, id) else {
            return Err(format!("The model {model} is not known here."));
        };
        Ok(Arc::new(RegistryTextModel(RegistryModel {
            registry,
            model: found,
            cwd: cwd.to_path_buf(),
        })))
    }
}

/// The tour extension plus the session-role record its memory writer checks.
pub struct OnboardingTour {
    tour: TourExtension,
    roles: Arc<SessionRoles>,
}

impl Extension for OnboardingTour {
    fn register(&self, api: &mut ExtensionApi) {
        let memory_denied = write_guard::denies_memory_writes(&api.profile);
        let roles = Arc::clone(&self.roles);
        let on_start: ExtensionHandler = Arc::new(move |_event, ctx| {
            let session = ctx.session_manager.session_id();
            roles.record(session, memory_denied);
            let mounted = ctx
                .loaded_extension_paths
                .iter()
                .any(|path| path == "<builtin:memory>");
            roles.record_memory_off(session, !mounted);
            Box::pin(async { Ok(EventResult::None) })
        });
        api.on(EventKind::SessionStart, on_start);
        self.tour.register(api);
    }
}

/// The tour extension for this process.
pub fn extension() -> OnboardingTour {
    let agent_dir = PathBuf::from(maho_core::config::get_agent_dir());
    let home = maho_core::config::home_dir_path();
    let env = |key: &str| std::env::var(key).ok();
    let mut scan = ScanOptions::new(
        default_homes(&env, Some(home.as_path())),
        Arc::new(maho_memory::redact::redact_secret_like_material),
    );
    scan.mhc_sessions = Some(PathBuf::from(maho_core::config::get_sessions_dir()));
    scan.home_dir = Some(home);
    scan.excluded.push(maho_isolation::settings::base_dir(Some(
        agent_dir.as_path(),
    )));
    let roles = Arc::new(SessionRoles::default());
    let tour = TourExtension::new(TourSettings {
        skills_root: maho_skills::bundled_skills_root().unwrap_or_else(|| agent_dir.join("skills")),
        agent_dir,
        scan,
        probe: ProcessProbe {
            start_identity: Arc::new(maho_isolation::owner::process_start_token),
            ..ProcessProbe::default()
        },
        applier: Some(Arc::new(MemoryFacts {
            roles: Arc::clone(&roles),
        })),
        models: Some(Arc::new(RegistryModels)),
        history: HistorySettings::default(),
        limits: UnderstandLimits::default(),
        log: Some(Arc::new(
            |event: &str, record: &serde_json::Map<String, Value>| {
                maho_core::session_log::SessionLogger::create(
                    Some(&maho_core::config::get_agent_dir()),
                    maho_core::session_log::SessionLoggerOptions {
                        mirror_to_stderr: Some(false),
                        ..Default::default()
                    },
                )
                .warn(event, Some(record));
            },
        )),
    });
    OnboardingTour { tour, roles }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact() -> FactRecord {
        FactRecord {
            text: "prefers short answers".to_owned(),
            about: None,
            date: "2026-12-11".to_owned(),
        }
    }

    #[test]
    fn a_recall_only_session_cannot_apply_onboarding_facts() {
        // Given a session that started with memory writes denied
        let roles = Arc::new(SessionRoles::default());
        roles.record("s-recall", true);
        let applier = MemoryFacts {
            roles: Arc::clone(&roles),
        };
        let missing = tempfile::tempdir().expect("dir");
        // When it applies chosen facts
        let refused = applier
            .apply("s-recall", missing.path(), &[fact()])
            .expect_err("refused before any write");
        // Then the refusal names the policy, and a later allowing record does not lift it
        assert!(refused.starts_with("memory_write_denied: "), "{refused}");
        roles.record("s-recall", false);
        assert!(roles.write_gate("s-recall").is_err());
    }

    #[test]
    fn a_session_without_the_memory_engine_applies_nothing() {
        let roles = Arc::new(SessionRoles::default());
        roles.record("s-off", false);
        roles.record_memory_off("s-off", true);
        let applier = MemoryFacts {
            roles: Arc::clone(&roles),
        };
        let dir = tempfile::tempdir().expect("dir");
        let outcome = applier.apply("s-off", dir.path(), &[]).expect("reported");
        assert!(matches!(outcome, ApplyOutcome::MemoryOff));
        // A reload that mounts the engine again lifts it.
        roles.record_memory_off("s-off", false);
        assert!(!roles.memory_off("s-off"));
    }

    #[test]
    fn an_unknown_session_fails_closed_and_a_writing_session_passes_the_gate() {
        // Given one session recorded as allowed to write and one never seen
        let roles = SessionRoles::default();
        roles.record("s-open", false);
        // When / Then
        assert_eq!(roles.write_gate("s-open"), Ok(()));
        let unknown = roles.write_gate("s-elsewhere").expect_err("unknown");
        assert!(unknown.contains(APPLY_ACTION), "{unknown}");
    }
}
