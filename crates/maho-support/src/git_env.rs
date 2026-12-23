//! Git commands that must not follow the repository of the process that started us.

use std::process::Command;

/// What git exports to its hooks and aliases, or a caller sets, to choose a repository, its
/// index and objects, the file `git config` writes, or the author of a commit.
const REPOSITORY_VARIABLES: [&str; 19] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_CONFIG",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
];

/// Makes `command` find its repository from its own folder and arguments: an mhc that runs inside a
/// git hook inherits variables that point git at the user's repository and index.
///
/// Call it before setting any of these variables for the command itself. Configuration passed in
/// `GIT_CONFIG_COUNT` and `GIT_CONFIG_PARAMETERS` stays, because CI hands over `safe.directory` and
/// credentials that way.
pub fn clear_repository_env(command: &mut Command) {
    for name in REPOSITORY_VARIABLES {
        command.env_remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn clears_the_repository_and_keeps_configuration() {
        let kept = [
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_CONFIG_PARAMETERS",
            "GIT_TERMINAL_PROMPT",
        ];
        let mut command = Command::new("git");
        for name in REPOSITORY_VARIABLES.into_iter().chain(kept) {
            command.env(name, "set");
        }
        clear_repository_env(&mut command);

        // A name without a value is removed from what the child inherits.
        let value = |wanted: &str| {
            command
                .get_envs()
                .find(|(name, _)| *name == OsStr::new(wanted))
                .map(|(_, value)| value)
        };
        for name in REPOSITORY_VARIABLES {
            assert_eq!(value(name), Some(None), "{name}");
        }
        for name in kept {
            assert_eq!(value(name), Some(Some(OsStr::new("set"))), "{name}");
        }
    }

    #[test]
    fn git_uses_the_folder_it_runs_in() {
        let dir = tempfile::tempdir().unwrap();
        let decoy = dir.path().join("decoy");
        let own = dir.path().join("own");
        std::fs::create_dir(&own).unwrap();
        let mut command = Command::new("git");
        command
            .args(["init", "--quiet"])
            .current_dir(&own)
            .env("GIT_DIR", &decoy)
            .env("GIT_WORK_TREE", dir.path());
        clear_repository_env(&mut command);

        assert!(command.status().unwrap().success());
        assert!(own.join(".git").is_dir());
        assert!(!decoy.exists());
    }

    #[test]
    fn git_config_writes_to_the_folder_it_runs_in() {
        let dir = tempfile::tempdir().unwrap();
        let decoy = dir.path().join("decoy");
        let git = |args: &[&str]| {
            let mut command = Command::new("git");
            command
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG", &decoy);
            clear_repository_env(&mut command);
            assert!(command.status().unwrap().success(), "git {args:?}");
        };
        git(&["init", "--quiet"]);
        git(&["config", "mhc.probe", "own"]);

        assert!(!decoy.exists());
        let config = std::fs::read_to_string(dir.path().join(".git/config")).unwrap();
        assert!(config.contains("probe = own"), "{config}");
    }
}
