//! Hierarchical project context files from
//! `maho-context-files` (docs/cleanroom/specs/init-deep.md), mounted as
//! `<builtin:context-files>`: the session-start init-deep advisor that offers to run the shipped
//! `init-deep` skill (profile-config-onboarding.md §6), the in-process `/init-deep [update]` when
//! that skill is not shipped, and `mhc init-deep`, which writes each `AGENTS.md` with a child
//! `mhc -p` run of this executable (read-only tools). `MAHO_CONTEXT_ADVICE=0`,
//! `init_deep.advise: false` or `--omo-senpi-init-deep-advisor-disabled` turns the advisor off.
//! The `omo` build does not mount this.

use std::sync::Arc;

/// The onboarding tour's claim marker and completion record under `agent_dir`; their locations
/// belong to `maho_onboarding`, so the advisor never spells them out itself.
fn onboarding_markers(agent_dir: &std::path::Path) -> [std::path::PathBuf; 2] {
    let state = maho_onboarding::tour::state_dir(agent_dir);
    [
        state.join(maho_onboarding::tour::state::CLAIM_FILE),
        state.join(maho_onboarding::tour::state::COMPLETION_FILE),
    ]
}

/// The context-files extension with this process's bundled skill root, the onboarding check
/// (onboarding must predate this process) and the session-log writer.
pub fn extension() -> maho_context_files::ContextFilesExtension {
    let started = std::time::SystemTime::now();
    maho_context_files::ContextFilesExtension {
        skills_root: maho_skills::bundled_skills_root(),
        onboarded_earlier: Some(Arc::new(move |agent_dir: &std::path::Path| {
            maho_context_files::advisor::onboarded_before(&onboarding_markers(agent_dir), started)
        })),
        log: Some(Arc::new(
            |event: &str, record: &serde_json::Map<String, serde_json::Value>| {
                maho_core::session_log::SessionLogger::create(
                    Some(&maho_core::config::get_agent_dir()),
                    Default::default(),
                )
                .info(event, Some(record));
            },
        )),
    }
}

/// Seconds one child model run may take.
pub const CHILD_TIMEOUT_SECS: u64 = 600;

/// `mhc init-deep ...`; returns the exit code.
pub fn run_init_deep_command(args: &[String]) -> Result<i32, String> {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let settings = maho_context_files::Settings::load(&cwd);
    // Offline runs stay offline in the children.
    let offline = std::env::var("PI_OFFLINE").is_ok_and(|v| !v.is_empty() && v != "0");
    let mut make_runner = |model: Option<String>| -> Box<dyn maho_context_files::Runner> {
        Box::new(maho_context_files::ChildRunner {
            executable: executable.clone(),
            model,
            extra_args: if offline {
                vec!["--offline".to_owned()]
            } else {
                Vec::new()
            },
            timeout: std::time::Duration::from_secs(CHILD_TIMEOUT_SECS),
        })
    };
    let output = maho_context_files::cli::run(args, &cwd, settings, &mut make_runner);
    if !output.stdout.is_empty() {
        maho_core::output_guard::maho_write_stdout(&format!("{}\n", output.stdout.trim_end()));
    }
    if !output.stderr.is_empty() {
        maho_core::output_guard::maho_write_stderr(&format!("{}\n", output.stderr.trim_end()));
    }
    Ok(output.code)
}

#[cfg(test)]
mod tests {
    use maho_context_files::ContextFilesExtension;
    use maho_ext_api::{
        EventBus, Extension, ExtensionApi, ExtensionRuntime, ExtensionSessionProfile,
        LoadedExtension, Skill, SourceInfo,
    };

    fn registered_commands(extension: &ContextFilesExtension) -> Vec<String> {
        let cwd = std::env::temp_dir();
        let mut api = ExtensionApi::new(
            LoadedExtension::new("<builtin:context-files>", cwd, SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        extension.register(&mut api);
        api.registered
            .commands
            .iter()
            .map(|command| command.name.clone())
            .collect()
    }

    fn skill(root: &std::path::Path) -> Skill {
        Skill {
            name: "init-deep".into(),
            description: "context files".into(),
            file_path: root
                .join("init-deep/SKILL.md")
                .to_string_lossy()
                .into_owned(),
            base_dir: root.join("init-deep").to_string_lossy().into_owned(),
            source_info: SourceInfo::default(),
            disable_model_invocation: false,
            provenance: None,
            allowed_set: None,
        }
    }

    #[test]
    fn given_shipped_skill_when_registered_then_bare_init_deep_expands_the_skill() {
        let root = tempfile::tempdir().expect("skills root");
        std::fs::create_dir_all(root.path().join("init-deep")).expect("skill dir");
        std::fs::write(
            root.path().join("init-deep/SKILL.md"),
            "---\nname: init-deep\n---\n",
        )
        .expect("skill");
        let extension = ContextFilesExtension {
            skills_root: Some(root.path().to_path_buf()),
            ..ContextFilesExtension::default()
        };
        let commands = registered_commands(&extension);
        assert!(
            !commands.iter().any(|name| name == "init-deep"),
            "{commands:?}"
        );
        let skills = [skill(root.path())];
        assert_eq!(
            maho_skills::resolve_bare_skill_command("/init-deep --x", &skills, &commands),
            maho_skills::BareCommandOutcome::Expand("/skill:init-deep --x".into())
        );
    }

    #[test]
    fn given_a_completed_tour_then_the_advisor_sees_onboarding_from_an_earlier_process() {
        use maho_onboarding::tour::{ProcessProbe, TourState, state_dir};
        let agent = tempfile::tempdir().expect("agent dir");
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let markers = super::onboarding_markers(agent.path());
        assert!(!maho_context_files::advisor::onboarded_before(
            &markers, later
        ));
        // when the tour records its completion through its own state
        TourState::new(state_dir(agent.path()), ProcessProbe::default())
            .complete()
            .expect("complete");
        // then the advisor's onboarding check finds it
        assert!(maho_context_files::advisor::onboarded_before(
            &markers, later
        ));
    }

    #[test]
    fn given_no_shipped_skill_when_registered_then_the_in_process_command_stays() {
        let root = tempfile::tempdir().expect("empty skills root");
        let extension = ContextFilesExtension {
            skills_root: Some(root.path().to_path_buf()),
            ..ContextFilesExtension::default()
        };
        assert!(
            registered_commands(&extension)
                .iter()
                .any(|name| name == "init-deep")
        );
    }
}
