use maho_cli::cli::{args::Args, command_words::COMMAND_WORDS, help_fast_path::*};
#[test]
fn plain_help_excludes_print_and_modes() {
    let mut args = Args {
        help: true,
        ..Default::default()
    };
    assert!(is_plain_help_request(&args));
    args.print = true;
    assert!(!is_plain_help_request(&args));
}
#[test]
fn no_extension_help_needs_no_cache_and_trust_override_wins() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(
        cached_help_flags(
            &["--help".to_owned(), "--no-extensions".to_owned()],
            false,
            directory.path(),
            directory.path(),
            "1"
        ),
        Some(Vec::new())
    );
    let args = Args {
        project_trust_override: Some(false),
        ..Default::default()
    };
    assert!(
        !resolve_help_project_trust(
            &args,
            directory.path().to_str().unwrap(),
            directory.path().to_str().unwrap()
        )
        .unwrap()
    );
}

/// The command phrases of the `Commands:` block of `help.txt` (docs/cleanroom/specs/cli-surface.md
/// section 1): each `  mhc ` line yields the bare words before the first `<`, `[` or `-` token or
/// the description gap; ` | ` separates alternative phrases. The `mhc <command> --help` line and
/// wrapped description lines yield nothing.
pub fn parse_help_command_phrases(help_text: &str) -> Vec<String> {
    commands_block(help_text)
        .into_iter()
        .flat_map(command_line_phrases)
        .collect()
}

fn commands_block(help_text: &str) -> Vec<&str> {
    help_text
        .lines()
        .skip_while(|line| line.trim_end() != "Commands:")
        .skip(1)
        .take_while(|line| !line.trim().is_empty())
        .collect()
}

fn command_line_phrases(line: &str) -> Vec<String> {
    let Some(rest) = line.strip_prefix("  mhc ") else {
        return Vec::new();
    };
    if rest.starts_with("<command> --help") {
        return Vec::new();
    }
    let usage = rest.split("  ").next().unwrap_or_default();
    let mut phrases = Vec::new();
    let mut words: Vec<&str> = Vec::new();
    for token in usage.split(' ') {
        if token == "|" {
            if !words.is_empty() {
                phrases.push(words.join(" "));
                words.clear();
            }
            continue;
        }
        let bare = !token.is_empty()
            && token
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && !token.starts_with('-');
        if !bare {
            break;
        }
        words.push(token);
    }
    if !words.is_empty() {
        phrases.push(words.join(" "));
    }
    phrases
}

fn compare_with_command_table(help_text: &str) -> Result<(), String> {
    let listed = parse_help_command_phrases(help_text);
    let mut problems = Vec::new();
    for word in COMMAND_WORDS {
        if !listed.iter().any(|phrase| phrase == word) {
            problems.push(format!("help.txt does not list the command `{word}`"));
        }
    }
    for phrase in &listed {
        if !COMMAND_WORDS.contains(&phrase.as_str()) {
            problems.push(format!(
                "help.txt lists `{phrase}` but command_words.rs has no entry for it"
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

#[test]
fn help_commands_equal_the_command_table() {
    // Given the shipped help text.
    let help_text = include_str!("../src/cli/help.txt");
    // When its Commands block is parsed.
    let listed = parse_help_command_phrases(help_text);
    // Then it yields the multi-word and alternative phrases, and equals the command table exactly.
    assert!(listed.iter().any(|phrase| phrase == "models discover"));
    for alternative in ["home", "setup", "init-deep", "memory", "import-omo"] {
        assert!(
            listed.iter().any(|phrase| phrase == alternative),
            "{listed:?}"
        );
    }
    if let Err(problems) = compare_with_command_table(help_text) {
        panic!("{problems}");
    }
}

#[test]
fn a_removed_help_line_is_named_in_the_failure() {
    let help_text = include_str!("../src/cli/help.txt");
    for phrase in COMMAND_WORDS {
        // Given a copy of help.txt without the line listing this phrase.
        let scratch: String = help_text
            .lines()
            .filter(|line| {
                !command_line_phrases(line)
                    .iter()
                    .any(|listed| listed == phrase)
            })
            .map(|line| format!("{line}\n"))
            .collect();
        // When it is compared with the command table.
        let error = compare_with_command_table(&scratch)
            .expect_err(&format!("removing `{phrase}` must be detected"));
        // Then the failure names the missing phrase.
        assert!(
            error.contains(&format!("`{phrase}`")),
            "expected the failure to name `{phrase}`, got: {error}"
        );
    }
}

// senpi help-fast-path.ts `resolveHelpProjectTrust` / `helpFlagsScope`: a help screen trusts a
// project without trust-requiring resources, otherwise only a RECORDED decision lets it in.
#[test]
fn help_trust_reads_only_a_recorded_decision_and_the_scope_mirrors_the_launch() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    let agent = root.path().join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::create_dir_all(
        cwd.join(maho_core::config::config_dir_name())
            .join("extensions"),
    )
    .unwrap();
    let (cwd_text, agent_text) = (cwd.to_str().unwrap(), agent.to_str().unwrap());
    let args = Args {
        help: true,
        extensions: vec!["./ext.js".to_owned()],
        ..Default::default()
    };
    assert!(
        !resolve_help_project_trust(&args, cwd_text, agent_text).unwrap(),
        "unrecorded project stays untrusted"
    );
    maho_core::trust_manager::ProjectTrustStore::new(agent_text)
        .set(cwd_text, Some(true))
        .unwrap();
    assert!(
        resolve_help_project_trust(&args, cwd_text, agent_text).unwrap(),
        "a recorded trust lets it in"
    );
    let override_args = Args {
        project_trust_override: Some(false),
        ..args.clone()
    };
    assert!(
        !resolve_help_project_trust(&override_args, cwd_text, agent_text).unwrap(),
        "the explicit override wins"
    );
    let scope = help_flags_scope(&args, &cwd, &agent, true);
    assert_eq!(
        scope.cli_extension_paths,
        vec![std::path::PathBuf::from("./ext.js")]
    );
    assert!(!scope.no_extensions && scope.project_trusted);
    assert_eq!((scope.cwd, scope.agent_dir), (cwd.clone(), agent.clone()));
}
