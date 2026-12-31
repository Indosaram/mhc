//! Finding Claude Code commands, skill roots and plugin components on disk
//! (`docs/cleanroom/specs/claude-code-compat.md` §1, §2.1, §2.2, §5, §6, §7, §11, §12).

use maho_ext_hooks::claude_plugins::{ClaudeLocations, discover_plugins};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

/// Directory names never walked while scanning a commands directory (besides dot-directories).
const SKIPPED_DIRS: [&str; 4] = ["node_modules", "target", "dist", "build"];
const SKILL_FILE: &str = "SKILL.md";

/// Where a Claude command came from, highest precedence first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommandSource {
    Project,
    User,
    Plugin,
    PluginSkill,
}

/// One command read from a Claude Code file.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeCommand {
    pub name: String,
    pub source: CommandSource,
    /// Plugin name for plugin commands and plugin skill commands.
    pub plugin: Option<String>,
    /// The plugin's install directory, substituted for `${CLAUDE_PLUGIN_ROOT}`.
    pub plugin_root: Option<PathBuf>,
    /// The Markdown file the command was read from (`SKILL.md` for skill commands).
    pub file: PathBuf,
    /// Listing text without the source label.
    pub description: String,
    pub argument_hint: Option<String>,
    /// Raw `model` front matter value.
    pub model: Option<Value>,
    pub agent: Option<String>,
    pub subtask: bool,
    /// Body without front matter, placeholders untouched.
    pub body: String,
    /// The skill directory, for plugin skill commands.
    pub skill_dir: Option<PathBuf>,
    /// For a plain-stem alias of a nested command: the full name it stands for.
    pub alias_of: Option<String>,
}

impl ClaudeCommand {
    /// `user`, `project` or `plugin <name>`.
    pub fn source_label(&self) -> String {
        match self.source {
            CommandSource::Project => "project".to_owned(),
            CommandSource::User => "user".to_owned(),
            CommandSource::Plugin | CommandSource::PluginSkill => {
                format!("plugin {}", self.plugin.as_deref().unwrap_or_default())
            }
        }
    }

    /// The description shown in autocomplete, `/help` and `get_commands`.
    pub fn listing_description(&self) -> String {
        let mut label = self.source_label();
        if let Some(full) = &self.alias_of {
            label.push_str(&format!(", alias of /{full}"));
        }
        if self.description.is_empty() {
            format!("({label})")
        } else {
            format!("{} ({label})", self.description)
        }
    }

    /// Runs through the `task` tool instead of the current session (§4).
    pub fn routed(&self) -> bool {
        self.agent.is_some() || self.subtask
    }
}

/// The result of one discovery pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeDiscovery {
    /// Commands in precedence order, one per name (aliases last).
    pub commands: Vec<ClaudeCommand>,
    /// Skill roots for `resources_discover`, in §7 order.
    pub skill_roots: Vec<PathBuf>,
    /// Project directories that exist but were not loaded because the project is not trusted.
    pub skipped_project_dirs: Vec<PathBuf>,
    /// Debug-log lines (unreadable files, plugin problems, shadowed commands).
    pub log: Vec<String>,
}

/// Command files under `root`: `(name, path)` sorted by name. `recursive` walks subdirectories
/// (names joined with `/`); a missing directory yields nothing.
pub fn scan_command_files(root: &Path, recursive: bool) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let mut visited = HashSet::new();
    walk(root, "", recursive, &mut visited, &mut found);
    found.sort_by(|left, right| left.0.cmp(&right.0));
    found
}

fn walk(
    dir: &Path,
    prefix: &str,
    recursive: bool,
    visited: &mut HashSet<PathBuf>,
    found: &mut Vec<(String, PathBuf)>,
) {
    // The canonical path guards against symlink cycles: a directory is walked at most once.
    let Ok(canonical) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        // `metadata` follows symlinks, so a link to a file or directory counts as its target.
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            if recursive && !name.starts_with('.') && !SKIPPED_DIRS.contains(&name.as_str()) {
                walk(
                    &path,
                    &format!("{prefix}{name}/"),
                    recursive,
                    visited,
                    found,
                );
            }
        } else if metadata.is_file()
            && let Some(stem) = name.strip_suffix(".md")
            && !stem.is_empty()
        {
            found.push((format!("{prefix}{stem}"), path));
        }
    }
}

fn non_blank_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Reads one Markdown command file. `Err` carries the reason for the debug log.
pub fn read_command_file(
    name: &str,
    path: &Path,
    source: CommandSource,
) -> Result<ClaudeCommand, String> {
    let raw = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let parsed =
        maho_core::frontmatter::parse_frontmatter(&raw).map_err(|error| error.to_string())?;
    let front = &parsed.frontmatter;
    Ok(ClaudeCommand {
        name: name.to_owned(),
        source,
        plugin: None,
        plugin_root: None,
        file: path.to_owned(),
        description: maho_core::prompt_templates::template_description(front, &parsed.body),
        argument_hint: non_blank_string(front.get("argument-hint")),
        model: front.get("model").cloned(),
        agent: non_blank_string(front.get("agent")),
        subtask: front.get("subtask").and_then(Value::as_bool) == Some(true),
        body: parsed.body,
        skill_dir: None,
        alias_of: None,
    })
}

/// Reads the `SKILL.md` of a plugin skill directory as the `<plugin>:<skill>` command (§6.2).
pub fn read_plugin_skill(
    plugin: &str,
    plugin_root: &Path,
    skill_dir: &Path,
) -> Result<ClaudeCommand, String> {
    let file = skill_dir.join(SKILL_FILE);
    let raw = std::fs::read_to_string(&file).map_err(|error| error.to_string())?;
    let parsed =
        maho_core::frontmatter::parse_frontmatter(&raw).map_err(|error| error.to_string())?;
    let front = &parsed.frontmatter;
    let skill_name = non_blank_string(front.get("name")).unwrap_or_else(|| {
        skill_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    Ok(ClaudeCommand {
        name: format!("{plugin}:{skill_name}"),
        source: CommandSource::PluginSkill,
        plugin: Some(plugin.to_owned()),
        plugin_root: Some(plugin_root.to_owned()),
        file,
        description: non_blank_string(front.get("description")).unwrap_or_default(),
        argument_hint: None,
        model: front.get("model").cloned(),
        agent: None,
        subtask: false,
        body: parsed.body,
        skill_dir: Some(skill_dir.to_owned()),
        alias_of: None,
    })
}

/// Child directories of a plugin `skills/` directory that hold a `SKILL.md`, sorted.
fn plugin_skill_dirs(skills_root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(skills_root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join(SKILL_FILE).is_file())
        .collect();
    dirs.sort();
    dirs
}

/// Whether `<cwd>/.claude` is the user's Claude directory itself (a session started in `~`).
fn project_is_user_dir(cwd: &Path, locations: &ClaudeLocations) -> bool {
    match (
        std::fs::canonicalize(cwd.join(".claude")),
        std::fs::canonicalize(&locations.claude_dir),
    ) {
        (Ok(project), Ok(user)) => project == user,
        _ => false,
    }
}

fn load_dir(
    dir: &Path,
    recursive: bool,
    source: CommandSource,
    log: &mut Vec<String>,
    out: &mut Vec<ClaudeCommand>,
) {
    for (name, path) in scan_command_files(dir, recursive) {
        match read_command_file(&name, &path, source) {
            Ok(command) => out.push(command),
            Err(reason) => log.push(format!(
                "Claude command file {} skipped: {reason}",
                path.display()
            )),
        }
    }
}

/// Discovers every Claude command and skill root for a session in `cwd`.
pub fn discover(locations: &ClaudeLocations, cwd: &Path, project_trusted: bool) -> ClaudeDiscovery {
    let mut discovery = ClaudeDiscovery::default();
    let mut candidates: Vec<ClaudeCommand> = Vec::new();

    let project_claude = cwd.join(".claude");
    let project_dirs = [
        project_claude.join("commands"),
        project_claude.join("skills"),
    ];
    let has_project = !project_is_user_dir(cwd, locations);
    if has_project && project_trusted {
        load_dir(
            &project_dirs[0],
            true,
            CommandSource::Project,
            &mut discovery.log,
            &mut candidates,
        );
    } else if has_project {
        discovery.skipped_project_dirs = project_dirs
            .iter()
            .filter(|dir| dir.is_dir())
            .cloned()
            .collect();
    }
    load_dir(
        &locations.claude_dir.join("commands"),
        true,
        CommandSource::User,
        &mut discovery.log,
        &mut candidates,
    );

    let user_skills = locations.claude_dir.join("skills");
    if user_skills.is_dir() {
        discovery.skill_roots.push(user_skills);
    }
    if has_project && project_trusted && project_dirs[1].is_dir() {
        discovery.skill_roots.push(project_dirs[1].clone());
    }

    let plugins = discover_plugins(locations, cwd);
    discovery.log.extend(plugins.log);
    for problem in plugins.problems {
        discovery.log.push(format!(
            "Claude Code plugin {} skipped: {} (installPath {})",
            problem.key, problem.reason, problem.install_path
        ));
    }
    let mut skill_commands = Vec::new();
    for plugin in &plugins.plugins {
        let root = &plugin.install_path;
        let mut plugin_commands = Vec::new();
        load_dir(
            &root.join("commands"),
            false,
            CommandSource::Plugin,
            &mut discovery.log,
            &mut plugin_commands,
        );
        for mut command in plugin_commands {
            command.name = format!("{}:{}", plugin.name, command.name);
            command.plugin = Some(plugin.name.clone());
            command.plugin_root = Some(root.clone());
            candidates.push(command);
        }
        let skills_root = root.join("skills");
        if skills_root.is_dir() {
            discovery.skill_roots.push(skills_root.clone());
            for dir in plugin_skill_dirs(&skills_root) {
                match read_plugin_skill(&plugin.name, root, &dir) {
                    Ok(command) => skill_commands.push(command),
                    Err(reason) => discovery.log.push(format!(
                        "Claude plugin skill {} skipped: {reason}",
                        dir.join(SKILL_FILE).display()
                    )),
                }
            }
        }
    }
    candidates.extend(skill_commands);

    // Precedence among Claude sources: candidates are already in project > user > plugin >
    // plugin skill order, so the first command of a name wins.
    let mut seen = BTreeSet::new();
    for command in candidates {
        if seen.insert(command.name.clone()) {
            discovery.commands.push(command);
        } else {
            discovery.log.push(format!(
                "Claude command /{} from {} is shadowed by a higher-precedence file",
                command.name,
                command.file.display()
            ));
        }
    }
    discovery.commands.extend(stem_aliases(&discovery.commands));
    discovery
}

/// Plain-stem aliases for nested user/project commands (`git/commit` also answers `/commit`) when
/// that stem belongs to exactly one nested command and to no other Claude command.
fn stem_aliases(commands: &[ClaudeCommand]) -> Vec<ClaudeCommand> {
    let names: BTreeSet<&str> = commands.iter().map(|c| c.name.as_str()).collect();
    let mut by_stem: BTreeMap<&str, Vec<&ClaudeCommand>> = BTreeMap::new();
    for command in commands {
        if let Some((_, stem)) = command.name.rsplit_once('/') {
            by_stem.entry(stem).or_default().push(command);
        }
    }
    by_stem
        .into_iter()
        .filter(|(stem, owners)| owners.len() == 1 && !names.contains(stem))
        .map(|(stem, owners)| {
            let mut alias = owners[0].clone();
            alias.alias_of = Some(alias.name.clone());
            alias.name = stem.to_owned();
            alias
        })
        .collect()
}

/// The info notice for project command/skill directories skipped in an untrusted project.
pub fn untrusted_notice(dirs: &[PathBuf]) -> String {
    let list = dirs
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Claude Code project files were not loaded because this project is not trusted: {list}. Trust the project with /trust to load them."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        locations: ClaudeLocations,
        cwd: PathBuf,
        root: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        let home = root.join("home");
        let cwd = root.join("project");
        fs::create_dir_all(&cwd).expect("cwd");
        Fixture {
            locations: ClaudeLocations {
                claude_dir: home.join(".claude"),
                home,
            },
            cwd,
            root,
            _tmp: tmp,
        }
    }

    fn install_plugin(fixture: &Fixture, key: &str, name: &str) -> PathBuf {
        let install = fixture.root.join("plugins").join(name);
        write(
            &install.join(".claude-plugin/plugin.json"),
            &json!({"name": name}).to_string(),
        );
        write(
            &fixture.locations.plugin_database_path(),
            &json!({"version": 2, "plugins": {(key): [{"scope": "user", "installPath": install}]}})
                .to_string(),
        );
        install
    }

    fn names(discovery: &ClaudeDiscovery) -> Vec<&str> {
        discovery.commands.iter().map(|c| c.name.as_str()).collect()
    }

    #[test]
    fn nested_names_skip_dot_build_dirs_and_symlink_loops() {
        // Given (T3) a nested command, a dot-directory, a build directory, a text file and a loop
        let fixture = fixture();
        let commands = fixture.locations.claude_dir.join("commands");
        write(&commands.join("git/commit.md"), "Commit the staged work");
        write(&commands.join(".drafts/x.md"), "draft");
        write(&commands.join("dist/y.md"), "built");
        write(&commands.join("notes.txt"), "not a command");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&commands, commands.join("loop")).expect("symlink");

        // When discovery runs
        let discovery = discover(&fixture.locations, &fixture.cwd, true);

        // Then only git/commit is a command (plus its unique plain-stem alias) and the walk ends
        assert_eq!(names(&discovery), ["git/commit", "commit"]);
        assert_eq!(
            discovery.commands[1].alias_of.as_deref(),
            Some("git/commit")
        );
    }

    #[test]
    fn front_matter_feeds_listing_hint_model_and_routing() {
        // Given (T4) front matter with description, hint, model, agent and subtask
        let fixture = fixture();
        let commands = fixture.locations.claude_dir.join("commands");
        write(
            &commands.join("deploy.md"),
            "---\ndescription: Ship it\nargument-hint: <env>\nmodel: sonnet\n---\nDeploy $1",
        );
        write(
            &commands.join("audit.md"),
            "---\nagent: explore\n---\nAudit",
        );
        write(&commands.join("fast.md"), "---\nsubtask: true\n---\nGo");
        write(
            &commands.join("greet.md"),
            "Say hi to $ARGUMENTS.\nsecond line",
        );
        write(
            &commands.join("broken.md"),
            "---\ndescription: [unterminated\n---\nbody",
        );

        // When discovery runs
        let discovery = discover(&fixture.locations, &fixture.cwd, true);
        let get = |name: &str| {
            discovery
                .commands
                .iter()
                .find(|c| c.name == name)
                .expect(name)
        };

        // Then the listing fields and routing keys are read and the broken file is skipped
        let deploy = get("deploy");
        assert!(deploy.listing_description().contains("Ship it"));
        assert!(deploy.listing_description().contains("user"));
        assert_eq!(deploy.argument_hint.as_deref(), Some("<env>"));
        assert_eq!(deploy.model, Some(json!("sonnet")));
        assert!(!deploy.routed());
        assert_eq!(get("audit").agent.as_deref(), Some("explore"));
        assert!(get("audit").routed());
        assert!(get("fast").routed());
        assert_eq!(get("greet").description, "Say hi to $ARGUMENTS.");
        assert!(!names(&discovery).contains(&"broken"));
        assert!(discovery.log.iter().any(|line| line.contains("broken.md")));
    }

    #[test]
    fn project_overrides_user_only_when_trusted() {
        // Given (T5) a user and a project command with the same name
        let fixture = fixture();
        write(
            &fixture.locations.claude_dir.join("commands/review.md"),
            "USER",
        );
        write(&fixture.cwd.join(".claude/commands/review.md"), "PROJECT");

        // When the project is trusted, then the project file wins
        let trusted = discover(&fixture.locations, &fixture.cwd, true);
        let review = &trusted.commands[0];
        assert_eq!(
            (review.name.as_str(), review.body.as_str()),
            ("review", "PROJECT")
        );
        assert!(trusted.skipped_project_dirs.is_empty());

        // When it is not trusted, then the user file is used and the project directory is named
        let untrusted = discover(&fixture.locations, &fixture.cwd, false);
        assert_eq!(untrusted.commands[0].body, "USER");
        let project_commands = fixture.cwd.join(".claude").join("commands");
        assert_eq!(
            untrusted.skipped_project_dirs,
            std::slice::from_ref(&project_commands)
        );
        assert!(
            untrusted_notice(&untrusted.skipped_project_dirs)
                .contains(&project_commands.display().to_string())
        );
    }

    #[test]
    fn plugin_commands_are_namespaced_and_not_recursive() {
        // Given (T12) an enabled user-scope plugin with a top-level and a nested command
        let fixture = fixture();
        let install = install_plugin(&fixture, "demo@market", "demo");
        write(
            &install.join("commands/run.md"),
            "Use ${CLAUDE_PLUGIN_ROOT}/bin/tool $ARGUMENTS",
        );
        write(&install.join("commands/sub/inner.md"), "inner");

        // When discovery runs
        let discovery = discover(&fixture.locations, &fixture.cwd, true);

        // Then only demo:run is registered, labelled with its plugin
        assert_eq!(names(&discovery), ["demo:run"]);
        let run = &discovery.commands[0];
        assert_eq!(run.plugin_root.as_deref(), Some(install.as_path()));
        assert!(run.listing_description().contains("plugin demo"));

        // When the plugin is disabled in Claude settings, then nothing from it is registered
        write(
            &fixture.locations.user_settings_path(),
            &json!({"enabledPlugins": {"demo@market": false}}).to_string(),
        );
        assert!(
            discover(&fixture.locations, &fixture.cwd, true)
                .commands
                .is_empty()
        );
    }

    #[test]
    fn plugin_skills_become_roots_and_namespaced_commands() {
        // Given (T13) a plugin skill and user/project skill directories
        let fixture = fixture();
        let install = install_plugin(&fixture, "demo@market", "demo");
        write(
            &install.join("skills/check/SKILL.md"),
            "---\nname: check\ndescription: Check things\n---\nRun the checks.",
        );
        write(&install.join("skills/.hidden/SKILL.md"), "hidden");
        write(
            &fixture.locations.claude_dir.join("skills/a/SKILL.md"),
            "---\nname: a\ndescription: a\n---\nA",
        );
        write(
            &fixture.cwd.join(".claude/skills/b/SKILL.md"),
            "---\nname: b\ndescription: b\n---\nB",
        );

        // When discovery runs in a trusted project (T15)
        let trusted = discover(&fixture.locations, &fixture.cwd, true);

        // Then the roots come in user, project, plugin order and demo:check is a command
        assert_eq!(
            trusted.skill_roots,
            [
                fixture.locations.claude_dir.join("skills"),
                fixture.cwd.join(".claude/skills"),
                install.join("skills"),
            ]
        );
        assert_eq!(names(&trusted), ["demo:check"]);
        let check = &trusted.commands[0];
        assert_eq!(
            check.skill_dir.as_deref(),
            Some(install.join("skills/check").as_path())
        );
        assert_eq!(check.listing_description(), "Check things (plugin demo)");

        // When the project is not trusted, then its skills root is left out and reported
        let untrusted = discover(&fixture.locations, &fixture.cwd, false);
        assert!(
            !untrusted
                .skill_roots
                .contains(&fixture.cwd.join(".claude/skills"))
        );
        assert_eq!(
            untrusted.skipped_project_dirs,
            [fixture.cwd.join(".claude/skills")]
        );
    }

    #[test]
    #[cfg(unix)]
    fn precedence_runs_project_user_plugin_then_plugin_skill() {
        // Given the same name from every Claude source
        let fixture = fixture();
        let install = install_plugin(&fixture, "demo@market", "demo");
        write(&install.join("commands/run.md"), "PLUGIN");
        write(
            &install.join("skills/run/SKILL.md"),
            "---\nname: run\n---\nSKILL",
        );
        write(
            &fixture.locations.claude_dir.join("commands/demo:run.md"),
            "USER",
        );

        // When discovery runs
        let discovery = discover(&fixture.locations, &fixture.cwd, true);

        // Then the user file wins over the plugin command and the plugin skill command
        assert_eq!(names(&discovery), ["demo:run"]);
        assert_eq!(discovery.commands[0].body, "USER");
    }

    #[test]
    fn an_ambiguous_stem_gets_no_alias() {
        // Given two nested commands with the same stem
        let fixture = fixture();
        let commands = fixture.locations.claude_dir.join("commands");
        write(&commands.join("git/commit.md"), "git");
        write(&commands.join("hg/commit.md"), "hg");

        // Then neither gets the bare alias
        let discovery = discover(&fixture.locations, &fixture.cwd, true);
        assert_eq!(names(&discovery), ["git/commit", "hg/commit"]);
    }
}
