//! The in-session onboarding tour from `maho-onboarding` (spec
//! `docs/cleanroom/specs/profile-config-onboarding.md` §4), mounted as `<builtin:onboarding>`:
//! `--onboard`, the welcome line, the first-prompt context, the `onboarding_*` tools and the
//! `omo.onboarding.*` RPCs. This module supplies what the tour crate leaves to the application:
//! the long-term memory writer, the registry-backed model, secret redaction, process liveness,
//! and the paths of this install.

use maho_memory::engine_session::{Engine, RegistryModel};
use maho_memory::facts_extraction::{FactsExtractionRecord, FactsPersonReference};
use maho_memory::facts_lane::TextModel as _;
use maho_onboarding::tour::{
    ApplyOutcome, FactApplier, FactRecord, HistorySettings, ModelFuture, ModelSource, ProcessProbe,
    ScanOptions, TourExtension, TourModel, TourSettings, UnderstandLimits, default_homes,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Writes chosen facts through the memory engine's facts lane.
struct MemoryFacts;

impl FactApplier for MemoryFacts {
    fn apply(
        &self,
        session_id: &str,
        cwd: &Path,
        facts: &[FactRecord],
    ) -> Result<ApplyOutcome, String> {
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

/// The tour extension for this process.
pub fn extension() -> TourExtension {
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
    TourExtension::new(TourSettings {
        skills_root: maho_skills::bundled_skills_root().unwrap_or_else(|| agent_dir.join("skills")),
        agent_dir,
        scan,
        probe: ProcessProbe {
            start_identity: Arc::new(maho_isolation::owner::process_start_token),
            ..ProcessProbe::default()
        },
        applier: Some(Arc::new(MemoryFacts)),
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
    })
}
