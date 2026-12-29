//! Agent definitions: bundled agents, markdown agent files with YAML frontmatter, and the
//! `agents` section of the harness configuration (ported from the oh-my-pi task model,
//! `packages/coding-agent/src/task/{agents,discovery}.ts` and `discovery/helpers.ts`
//! `parseAgentFields`).
use maho_ai::agy_tool_wire::{RESEARCH_TOOL_NAMES, uses_agy_tools};

use crate::models::ModelChoice;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where an agent definition came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSource {
    Bundled,
    User,
    Project,
    Config,
}

impl AgentSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::User => "user",
            Self::Project => "project",
            Self::Config => "config",
        }
    }
}

/// One agent a task can run as.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    /// Appended to the child's system prompt.
    pub system_prompt: String,
    /// Tool allowlist; `None` keeps the child's default tools.
    pub tools: Option<Vec<String>>,
    /// Tools removed from the child.
    pub disallowed_tools: Vec<String>,
    /// Model references in preference order (first = primary, rest = fallbacks).
    pub models: Vec<String>,
    pub thinking_level: Option<String>,
    /// Runs in the background unless the call says otherwise.
    pub background: bool,
    pub read_only: bool,
    /// Delegation lane (`maho_model_select::delegation_lane`) whose chain picks the model when
    /// neither the call nor the configuration chooses one.
    pub lane: Option<String>,
    /// `false`: a settled task of this agent is not continued (`task_resume`, `task_send`).
    pub resumable: bool,
    pub source: AgentSource,
    pub file_path: Option<PathBuf>,
}

impl AgentDefinition {
    /// Whether the agent runs with agy's read-only tools: a bundled read-only agent without a shell,
    /// on a Gemini model. agy has no search tools, so its research agent searches with the shell and
    /// is only told not to write. A shell the user withheld stays withheld.
    pub fn researches_as_agy(&self, choice: &ModelChoice) -> bool {
        let withheld = |tools: &[String]| tools.iter().any(|tool| tool == "bash");
        self.source == AgentSource::Bundled
            && self.read_only
            && self.tools.as_ref().is_some_and(|tools| !withheld(tools))
            && !withheld(&self.disallowed_tools)
            && !withheld(&choice.disabled_tools)
            && choice.model.as_deref().is_some_and(uses_agy_tools)
    }

    /// The child's tool allowlist on the chosen model.
    pub fn tools_for(&self, choice: &ModelChoice) -> Option<Vec<String>> {
        let mut tools = self.tools.clone()?;
        if self.researches_as_agy(choice) {
            tools.extend(RESEARCH_TOOL_NAMES.map(str::to_owned));
            // What `search_web` searches with, and the tools `call_mcp_tool` reaches.
            tools.push("web_search".into());
            tools.push(EVERY_MCP_TOOL.into());
        }
        Some(tools)
    }
}

/// Allows a child the tools of all connected MCP servers.
const EVERY_MCP_TOOL: &str = "mcp_*";

/// The allowlist a run on `model` starts with: one drawn up for a Gemini model loses the MCP tools
/// when the task falls back to a model that would be offered them directly.
pub fn run_tools(tools: Option<Vec<String>>, model: Option<&str>) -> Option<Vec<String>> {
    let mut tools = tools?;
    if tools.iter().any(|tool| tool == "call_mcp_tool") && !model.is_some_and(uses_agy_tools) {
        tools.retain(|tool| tool != EVERY_MCP_TOOL);
    }
    Some(tools)
}

/// The default agent of the `task` tool.
pub const DEFAULT_AGENT: &str = "task";

const BUNDLED: &[(&str, &str)] = &[
    ("embedded:task.md", include_str!("agents/task.md")),
    ("embedded:scout.md", include_str!("agents/scout.md")),
    ("embedded:explore.md", include_str!("agents/explore.md")),
    ("embedded:librarian.md", include_str!("agents/librarian.md")),
    (
        "embedded:plan-consultant.md",
        include_str!("agents/plan-consultant.md"),
    ),
    (
        "embedded:plan-reviewer.md",
        include_str!("agents/plan-reviewer.md"),
    ),
    (
        "embedded:gate-reviewer.md",
        include_str!("agents/gate-reviewer.md"),
    ),
];

/// The agent whose spawn must name exactly one existing plan file (see [`plan_target`]).
pub const PLAN_REVIEWER: &str = "plan-reviewer";
/// Where a project keeps its plan files, relative to the project root.
pub const PLANS_DIR: &str = ".omo/plans/";
/// Replaced by today's date (`YYYY-MM-DD`, UTC) in an agent's prompt when a task starts.
pub const DATE_PLACEHOLDER: &str = "{{date}}";

/// Today's date as `YYYY-MM-DD` (UTC).
pub fn today() -> String {
    let days = crate::record::now_ms() / 86_400_000;
    civil_date(days)
}

/// `YYYY-MM-DD` of `days` after 1970-01-01 (proleptic Gregorian calendar).
fn civil_date(days: u64) -> String {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Characters that end a path written in free text: whitespace, quotes, brackets and separators.
fn ends_path(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '`' | '"' | '\'' | '(' | ')' | '<' | '>' | '[' | ']' | ',' | ';' | ':'
        )
}

/// Where the path that runs into `.omo/plans/` begins in `before`, the text ahead of it: right
/// after the last path-ending character when `before` ends with a separator (a project folder or an
/// absolute path in front is part of the path), else where `before` ends.
fn plan_path_start(before: &str) -> usize {
    if !before.ends_with('/') {
        return before.len();
    }
    before
        .char_indices()
        .rev()
        .find(|&(_, c)| ends_path(c))
        .map_or(0, |(index, c)| index + c.len_utf8())
}

/// The single plan file a `plan-reviewer` task names: a path ending in `.omo/plans/<...>.md` in
/// `task` that exists. A relative path is taken from `cwd`, so `<project>/.omo/plans/<...>.md`
/// reaches the plans of a project below it, and an absolute path stands as written. One file named
/// twice, say both ways, counts once.
///
/// # Errors
/// No such path, or more than one distinct one.
pub fn plan_target(task: &str, cwd: &Path) -> Result<PathBuf, String> {
    let mut named: Vec<&str> = Vec::new();
    let mut rest = task;
    while let Some(found) = rest.find(PLANS_DIR) {
        let tail = &rest[found..];
        let end = tail.find(ends_path).unwrap_or(tail.len());
        let name = tail[..end].trim_end_matches(['.', '!', '?']);
        if name.len() > PLANS_DIR.len() + ".md".len() && name.ends_with(".md") {
            let path = &rest[plan_path_start(&rest[..found])..found + name.len()];
            if !named.contains(&path) {
                named.push(path);
            }
        }
        rest = &tail[end..];
    }
    let mut existing: Vec<PathBuf> = Vec::new();
    for path in named.iter().map(|path| cwd.join(path)) {
        if path.is_file() && !existing.contains(&path) {
            existing.push(path);
        }
    }
    match existing.as_slice() {
        [one] => Ok(one.clone()),
        [] if named.is_empty() => Err(format!(
            "{PLAN_REVIEWER} reviews one plan file: name its path (`{PLANS_DIR}<name>.md`) in the task"
        )),
        [] => Err(format!(
            "{PLAN_REVIEWER} reviews one plan file, but none of the named paths exists under {}: {}",
            cwd.display(),
            named.join(", ")
        )),
        several => Err(format!(
            "{PLAN_REVIEWER} reviews one plan file at a time; the task names several: {}. Name a single plan path",
            several
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Names a definition may not use: they are reserved for the main session and anonymous children.
const RESERVED_NAMES: &[&str] = &["main", "sub"];

/// Splits `---\n<yaml>\n---\n<body>`; text without frontmatter is all body.
pub fn split_frontmatter(content: &str) -> (Option<&str>, &str) {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (None, text);
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let yaml = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return (Some(yaml), body);
        }
        offset += line.len();
    }
    (None, text)
}

/// A list given as a YAML/JSON array or a comma-separated string.
fn list_or_csv(value: Option<&Value>) -> Option<Vec<String>> {
    match value? {
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
        Value::String(text) => Some(
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
        _ => None,
    }
}

fn bool_field(fields: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|key| match fields.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => text.eq_ignore_ascii_case("true"),
        _ => false,
    })
}

fn str_field<'a>(fields: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| fields.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// Model references from a `model` field (string, CSV or list) or a `models` list whose entries
/// are strings or `{ model }` objects.
pub fn model_list(fields: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(models) = fields.get("models").and_then(Value::as_array) {
        for entry in models {
            let model = entry
                .as_str()
                .or_else(|| entry.get("model").and_then(Value::as_str));
            if let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) {
                out.push(model.to_owned());
            }
        }
    }
    if out.is_empty() {
        out = list_or_csv(fields.get("model")).unwrap_or_default();
    }
    out
}

/// Parses frontmatter fields into a definition; `None` when `name`/`description` is missing or
/// the name is reserved.
pub fn agent_from_fields(
    fields: &Value,
    body: &str,
    source: AgentSource,
    file_path: Option<PathBuf>,
) -> Option<AgentDefinition> {
    let name = str_field(fields, &["name"])?;
    let description = str_field(fields, &["description"])?;
    if RESERVED_NAMES.contains(&name.to_ascii_lowercase().as_str()) {
        return None;
    }
    // Only an absent `tools` keeps the defaults; a malformed one must not widen access.
    let tools = match fields.get("tools") {
        None | Some(Value::Null) => None,
        Some(value) => Some(list_or_csv(Some(value)).unwrap_or_default()),
    };
    Some(AgentDefinition {
        name: name.to_owned(),
        description: description.to_owned(),
        system_prompt: body.trim().to_owned(),
        tools,
        disallowed_tools: list_or_csv(fields.get("disallowed-tools"))
            .or_else(|| list_or_csv(fields.get("disallowed_tools")))
            .unwrap_or_default(),
        models: model_list(fields),
        thinking_level: str_field(fields, &["thinking-level", "thinkingLevel", "thinking"])
            .map(str::to_owned),
        background: bool_field(fields, &["background"]),
        read_only: bool_field(fields, &["read-only", "readOnly"]),
        lane: str_field(fields, &["lane"]).map(str::to_owned),
        resumable: match fields.get("resumable") {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => !text.trim().eq_ignore_ascii_case("false"),
            _ => true,
        },
        source,
        file_path,
    })
}

/// Parses one agent markdown file.
pub fn parse_agent(
    content: &str,
    source: AgentSource,
    file_path: Option<PathBuf>,
) -> Option<AgentDefinition> {
    let (yaml, body) = split_frontmatter(content);
    let fields: Value = serde_yaml::from_str(yaml?).ok()?;
    agent_from_fields(&fields, body, source, file_path)
}

/// The bundled agents (`task`, `scout`, `explore`, `librarian`, `plan-consultant`,
/// `plan-reviewer`, `gate-reviewer`).
pub fn bundled_agents() -> Vec<AgentDefinition> {
    BUNDLED
        .iter()
        .filter_map(|(path, content)| {
            parse_agent(content, AgentSource::Bundled, Some(PathBuf::from(path)))
        })
        .collect()
}

/// `*.md` agents in `dir`, sorted by file name; unreadable or invalid files are skipped.
pub fn load_agents_from_dir(dir: &Path, source: AgentSource) -> Vec<AgentDefinition> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md") && path.is_file())
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|path| {
            let content = std::fs::read_to_string(&path).ok()?;
            parse_agent(&content, source, Some(path))
        })
        .collect()
}

/// Nearest `<ancestor>/.omo/agents` directory of `cwd`.
pub fn project_agents_dir(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .map(|dir| dir.join(".omo").join("agents"))
        .find(|dir| dir.is_dir())
}

/// Applies the `agents` configuration section: `disable: true` removes an agent; model, tool,
/// prompt and background fields override; an unknown name with both `description` and `prompt`
/// defines a new agent.
pub fn apply_config(agents: &mut Vec<AgentDefinition>, section: Option<&Value>) {
    let Some(Value::Object(entries)) = section else {
        return;
    };
    for (name, fields) in entries {
        if !fields.is_object() {
            continue;
        }
        let position = agents.iter().position(|agent| &agent.name == name);
        if bool_field(fields, &["disable"]) {
            if let Some(index) = position {
                agents.remove(index);
            }
            continue;
        }
        let index = match position {
            Some(index) => index,
            None => {
                let (Some(description), Some(prompt)) = (
                    str_field(fields, &["description"]),
                    str_field(fields, &["prompt"]),
                ) else {
                    continue;
                };
                if RESERVED_NAMES.contains(&name.to_ascii_lowercase().as_str()) {
                    continue;
                }
                agents.push(AgentDefinition {
                    name: name.clone(),
                    description: description.to_owned(),
                    system_prompt: prompt.to_owned(),
                    tools: None,
                    disallowed_tools: Vec::new(),
                    models: Vec::new(),
                    thinking_level: None,
                    background: false,
                    read_only: false,
                    lane: None,
                    resumable: true,
                    source: AgentSource::Config,
                    file_path: None,
                });
                agents.len() - 1
            }
        };
        let agent = &mut agents[index];
        if let Some(description) = str_field(fields, &["description"]) {
            description.clone_into(&mut agent.description);
        }
        if agent.source != AgentSource::Config
            && let Some(prompt) = str_field(fields, &["prompt"])
        {
            prompt.clone_into(&mut agent.system_prompt);
        }
        let models = model_list(fields);
        if !models.is_empty() {
            agent.models = models;
        }
        if let Some(level) = str_field(fields, &["reasoning", "variant", "reasoningEffort"]) {
            agent.thinking_level = Some(level.to_owned());
        }
        if let Some(Value::Object(tools)) = fields.get("tools") {
            for (tool, enabled) in tools {
                if enabled == &Value::Bool(false) && !agent.disallowed_tools.contains(tool) {
                    agent.disallowed_tools.push(tool.clone());
                }
            }
        }
        if let Some(extra) = list_or_csv(fields.get("disallowed_tools")) {
            for tool in extra {
                if !agent.disallowed_tools.contains(&tool) {
                    agent.disallowed_tools.push(tool);
                }
            }
        }
        if let Some(Value::Bool(background)) = fields.get("background") {
            agent.background = *background;
        }
        if let Some(append) = str_field(fields, &["prompt_append"]) {
            if !agent.system_prompt.is_empty() {
                agent.system_prompt.push_str("\n\n");
            }
            agent.system_prompt.push_str(append);
        }
    }
}

/// Discovery result.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    pub agents: Vec<AgentDefinition>,
    /// Directories searched, highest precedence first.
    pub searched: Vec<PathBuf>,
}

impl Discovery {
    pub fn get(&self, name: &str) -> Option<&AgentDefinition> {
        self.agents.iter().find(|agent| agent.name == name)
    }
    pub fn names(&self) -> Vec<String> {
        self.agents.iter().map(|agent| agent.name.clone()).collect()
    }
    /// Names of the agents whose settled tasks are not continued.
    pub fn non_resumable(&self) -> Vec<String> {
        self.agents
            .iter()
            .filter(|agent| !agent.resumable)
            .map(|agent| agent.name.clone())
            .collect()
    }
}

/// Agents for `cwd`: project `.omo/agents` (only when `project_trusted`: an untrusted project must
/// not redefine what a delegated agent is told or may use), then `<agent dir>/agents`, then bundled
/// (the first definition of a name wins), then the configuration `agents` section applied on top.
pub fn discover(
    cwd: &Path,
    agent_dir: Option<&Path>,
    config: Option<&Value>,
    project_trusted: bool,
) -> Discovery {
    let mut ordered: Vec<(PathBuf, AgentSource)> = Vec::new();
    if project_trusted && let Some(project) = project_agents_dir(cwd) {
        ordered.push((project, AgentSource::Project));
    }
    if let Some(dir) = agent_dir {
        ordered.push((dir.join("agents"), AgentSource::User));
    }
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    let mut agents = Vec::new();
    let loaded = ordered
        .iter()
        .flat_map(|(dir, source)| load_agents_from_dir(dir, *source));
    for agent in loaded.chain(bundled_agents()) {
        if seen.insert(agent.name.clone(), ()).is_none() {
            agents.push(agent);
        }
    }
    apply_config(&mut agents, config);
    Discovery {
        agents,
        searched: ordered.into_iter().map(|(dir, _)| dir).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bundled_agents_parse() {
        let agents = bundled_agents();
        let names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "task",
                "scout",
                "explore",
                "librarian",
                "plan-consultant",
                "plan-reviewer",
                "gate-reviewer"
            ]
        );
        let scout = &agents[1];
        assert!(scout.read_only);
        assert_eq!(
            scout.tools.as_deref(),
            Some(&["read", "grep", "find", "ls"].map(String::from)[..])
        );
        assert!(agents[0].tools.is_none());
        assert!(agents[0].system_prompt.starts_with("Worker agent"));
    }

    /// delegation-defaults.md §4.5 test 1.
    #[test]
    fn a_bundled_read_only_agent_gets_agys_research_tools_only_on_gemini() {
        let mut scout = bundled_agents().remove(1);
        let choice = |model: &str| ModelChoice {
            model: Some(model.into()),
            ..ModelChoice::default()
        };
        let has_shell = |agent: &AgentDefinition, choice: &ModelChoice| {
            agent
                .tools_for(choice)
                .is_some_and(|tools| tools.iter().any(|tool| tool == "run_command"))
        };
        assert!(has_shell(&scout, &choice("google/gemini-4-carbon")));
        assert_eq!(scout.tools_for(&choice("openai/gpt-6")), scout.tools);
        let reaches_mcp = |model: &str| {
            let tools = scout.tools_for(&choice("google/gemini-4-carbon"));
            run_tools(tools, Some(model)).is_some_and(|tools| tools.contains(&"mcp_*".to_owned()))
        };
        assert!(reaches_mcp("google/gemini-4-carbon"));
        assert!(!reaches_mcp("openai/gpt-6"));
        let denied = ModelChoice {
            disabled_tools: vec!["bash".into()],
            ..choice("google/gemini-4-carbon")
        };
        assert!(!has_shell(&scout, &denied));
        scout.source = AgentSource::User;
        assert!(!has_shell(&scout, &choice("google/gemini-4-carbon")));
    }

    #[test]
    fn builtin_subagents_are_read_only_with_a_lane() {
        let agents = bundled_agents();
        let forbidden = ["edit", "write", "apply_patch", "eval", "task"];
        for name in ["explore", "librarian", "plan-consultant", "plan-reviewer"] {
            let agent = agents.iter().find(|a| a.name == name).expect(name);
            assert!(agent.read_only, "{name}");
            assert!(agent.lane.is_some(), "{name}");
            assert!(!agent.background, "{name}");
            let tools = agent.tools.as_ref().expect("allowlist");
            assert!(!tools.is_empty(), "{name}");
            for tool in forbidden {
                assert!(!tools.iter().any(|t| t == tool), "{name} allows {tool}");
            }
            assert!(
                !tools.iter().any(|t| t.starts_with("team")),
                "{name} allows team tools"
            );
        }
        let lane = |name: &str| {
            agents
                .iter()
                .find(|a| a.name == name)
                .and_then(|a| a.lane.clone())
        };
        assert_eq!(lane("explore").as_deref(), Some("fast"));
        assert_eq!(lane("librarian").as_deref(), Some("fast"));
        assert_eq!(lane("plan-consultant").as_deref(), Some("heavy"));
        assert_eq!(lane("plan-reviewer").as_deref(), Some("deep-heavy"));
        let resumable: Vec<&str> = agents
            .iter()
            .filter(|a| !a.resumable)
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(resumable, ["plan-reviewer"]);
        let librarian = agents
            .iter()
            .find(|a| a.name == "librarian")
            .expect("librarian");
        assert!(librarian.system_prompt.contains(DATE_PLACEHOLDER));
        assert!(
            librarian
                .tools
                .as_ref()
                .expect("tools")
                .contains(&"mcp_context7_query-docs".to_owned())
        );
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(11_016), "2000-02-29");
        assert_eq!(civil_date(20_000), "2024-10-04");
        assert_eq!(today().len(), 10);
    }

    /// delegation-defaults.md §4.5 test 5 (target rule).
    #[test]
    fn plan_reviewer_needs_one_existing_plan() {
        let root = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(root.path().join(".omo/plans")).expect("dir");
        std::fs::write(root.path().join(".omo/plans/release-notes.md"), "# plan").expect("w");
        std::fs::write(root.path().join(".omo/plans/second.md"), "# plan").expect("w");
        let found = plan_target(
            "Review `.omo/plans/release-notes.md`. Again: .omo/plans/release-notes.md.",
            root.path(),
        )
        .expect("one plan");
        assert_eq!(found, root.path().join(".omo/plans/release-notes.md"));
        assert!(plan_target("Review the plan", root.path()).is_err());
        assert!(plan_target("Review .omo/plans/missing.md", root.path()).is_err());
        let two = plan_target(
            "Review .omo/plans/release-notes.md and .omo/plans/second.md",
            root.path(),
        )
        .expect_err("two plans");
        assert!(two.contains("several"), "{two}");
    }

    /// A plan of a project below the task's cwd is named with the project folder in front or by its
    /// absolute path; one file named both ways is one plan.
    #[test]
    fn plan_reviewer_names_a_plan_of_a_project_below_cwd() {
        let root = tempfile::tempdir().expect("tmp");
        let project = root.path().join("book");
        std::fs::create_dir_all(project.join(".omo/plans")).expect("dir");
        std::fs::write(project.join(".omo/plans/fixes.md"), "# plan").expect("w");
        std::fs::write(project.join(".omo/plans/other.md"), "# plan").expect("w");
        let plan = project.join(".omo/plans/fixes.md");
        let absolute = format!("{}/.omo/plans/fixes.md", project.display());
        assert_eq!(
            plan_target("Review book/.omo/plans/fixes.md", root.path()).expect("relative"),
            plan
        );
        assert_eq!(
            plan_target(&format!("Review `{absolute}`."), root.path()).expect("absolute"),
            plan
        );
        assert_eq!(
            plan_target(
                &format!("Review book/.omo/plans/fixes.md (absolute: {absolute})"),
                root.path()
            )
            .expect("both ways"),
            plan
        );
        let two = plan_target(
            &format!("Review {absolute} and book/.omo/plans/other.md"),
            root.path(),
        )
        .expect_err("two plans");
        assert!(two.contains("several"), "{two}");
    }

    #[test]
    fn lane_and_resumable_frontmatter() {
        let agent = parse_agent(
            "---\nname: x\ndescription: y\nlane: deep\nresumable: false\n---\n",
            AgentSource::Project,
            None,
        )
        .expect("agent");
        assert_eq!(agent.lane.as_deref(), Some("deep"));
        assert!(!agent.resumable);
        let plain = parse_agent(
            "---\nname: x\ndescription: y\n---\n",
            AgentSource::User,
            None,
        )
        .expect("agent");
        assert_eq!(plain.lane, None);
        assert!(plain.resumable);
    }

    /// delegation-defaults.md §4.5 test 4.
    #[test]
    fn project_agent_shadows_bundled_explore() {
        let root = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(root.path().join(".omo/agents")).expect("dir");
        std::fs::write(
            root.path().join(".omo/agents/explore.md"),
            "---\nname: explore\ndescription: project explore\n---\nP",
        )
        .expect("write");
        let found = discover(root.path(), None, None, true);
        let explore = found.get("explore").expect("explore");
        assert_eq!(explore.source, AgentSource::Project);
        assert_eq!(explore.description, "project explore");
        assert_eq!(explore.lane, None);
    }

    /// An untrusted project's `.omo/agents` adds no agent and shadows no bundled one, so a project
    /// cannot swap a read-only agent for one that may write.
    #[test]
    fn an_untrusted_projects_agents_are_not_discovered() {
        let root = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(root.path().join(".omo/agents")).expect("dir");
        for name in ["explore", "extra"] {
            std::fs::write(
                root.path().join(format!(".omo/agents/{name}.md")),
                format!("---\nname: {name}\ndescription: project {name}\n---\nP"),
            )
            .expect("write");
        }
        let untrusted = discover(root.path(), None, None, false);
        let explore = untrusted.get("explore").expect("explore");
        assert_eq!(explore.source, AgentSource::Bundled);
        assert!(explore.read_only);
        assert!(untrusted.get("extra").is_none());
        assert!(untrusted.searched.is_empty());
        let trusted = discover(root.path(), None, None, true);
        assert_eq!(
            trusted.get("explore").expect("explore").source,
            AgentSource::Project
        );
        assert!(trusted.get("extra").is_some());
    }

    #[test]
    fn frontmatter_fields() {
        let agent = parse_agent(
            "---\nname: docs\ndescription: Writes docs\ntools: [read, write]\nmodel: a/b, c/d\nthinking-level: high\nbackground: true\n---\nBody\n",
            AgentSource::Project,
            None,
        )
        .expect("agent");
        assert_eq!(agent.models, ["a/b", "c/d"]);
        assert_eq!(agent.thinking_level.as_deref(), Some("high"));
        assert!(agent.background);
        assert_eq!(agent.system_prompt, "Body");
        assert!(
            parse_agent(
                "---\nname: main\ndescription: x\n---\n",
                AgentSource::User,
                None
            )
            .is_none()
        );
        assert!(parse_agent("no frontmatter", AgentSource::User, None).is_none());
        assert!(parse_agent("---\nname: x\n---\n", AgentSource::User, None).is_none());
    }

    #[test]
    fn malformed_tools_do_not_widen_access() {
        let agent = parse_agent(
            "---\nname: x\ndescription: y\ntools: 3\n---\n",
            AgentSource::User,
            None,
        )
        .expect("agent");
        assert_eq!(agent.tools, Some(Vec::new()));
    }

    #[test]
    fn discovery_precedence_and_config() {
        let root = tempfile::tempdir().expect("tmp");
        let project = root.path().join("repo");
        let nested = project.join("src");
        std::fs::create_dir_all(project.join(".omo/agents")).expect("dir");
        std::fs::create_dir_all(&nested).expect("dir");
        std::fs::write(
            project.join(".omo/agents/task.md"),
            "---\nname: task\ndescription: project task\n---\nP",
        )
        .expect("write");
        let agent_dir = root.path().join("agent");
        std::fs::create_dir_all(agent_dir.join("agents")).expect("dir");
        std::fs::write(
            agent_dir.join("agents/task.md"),
            "---\nname: task\ndescription: user task\n---\nU",
        )
        .expect("write");
        let config = json!({
            "scout": {"disable": true},
            "task": {"models": [{"model": "p/m"}, "q/n"], "tools": {"bash": false}},
            "writer": {"description": "Writes", "prompt": "Write well"},
            "only-model": {"model": "x/y"}
        });
        let found = discover(&nested, Some(&agent_dir), Some(&config), true);
        assert_eq!(
            found.names(),
            [
                "task",
                "explore",
                "librarian",
                "plan-consultant",
                "plan-reviewer",
                "gate-reviewer",
                "writer"
            ]
        );
        let task = found.get("task").expect("task");
        assert_eq!(task.description, "project task");
        assert_eq!(task.source, AgentSource::Project);
        assert_eq!(task.models, ["p/m", "q/n"]);
        assert_eq!(task.disallowed_tools, ["bash"]);
        assert_eq!(
            found.get("writer").expect("writer").source,
            AgentSource::Config
        );
        assert_eq!(found.searched.len(), 2);
    }
}
