//! Long-term memory from `maho-memory`. Mounts `<builtin:memory>`: the mnemopi SQLite tools
//! (`retain`, `recall`, `memory_get`, `memory_forget`, first-turn auto-recall) and the git-backed
//! memory engine (prompt projection, `memory_apply_patch`, `memory_search`, note recall, the facts
//! and reflection lanes, `/reflect`, `/dream`, `/memory`). Serves the memory MCP server
//! (`mhc memory mcp`, `--memory-mcp`, and the legacy `--omo-memory-mcp` entry) and runs
//! `mhc memory ...` from the shell, including `run-lane` and the import of the legacy Markdown store.
use maho_ext_api::{PERMISSION_PRESET_FLAG, PERMISSION_RULES_FLAG};
use maho_ext_permission_system::cli::combine_permission_flag;
use maho_memory::banks::{DEFAULT_BANK, Scoping};
use maho_memory::legacy::{ImportOptions, default_root, import};
use maho_memory::{MemoryContext, MemoryExtension, ServerConfig};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// The options of `mhc memory run-lane`.
#[derive(Debug, PartialEq, Eq)]
struct RunLane {
    identity: String,
    cwd: PathBuf,
    facts_session: Option<PathBuf>,
    /// The launching session's `--exclude-tools`, `--permission-preset`, `--permission` and
    /// `--no-mcp`, passed on to every model session the lane starts.
    permissions: maho_ext_api::ChildPermissions,
}

impl RunLane {
    fn parse(rest: &[String], cwd: &Path) -> Result<Self, String> {
        let mut identity: Option<&str> = None;
        let mut lane_cwd = cwd.to_path_buf();
        let mut facts_session: Option<PathBuf> = None;
        let mut permissions = maho_ext_api::ChildPermissions::default();
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--identity" => identity = Some(iter.next().ok_or("--identity needs an id")?),
                "--cwd" => lane_cwd = PathBuf::from(iter.next().ok_or("--cwd needs a directory")?),
                "--facts-session" => {
                    facts_session = Some(PathBuf::from(
                        iter.next().ok_or("--facts-session needs a session file")?,
                    ))
                }
                "--exclude-tools" => {
                    let list = iter.next().ok_or("--exclude-tools needs a tool list")?;
                    for tool in list
                        .split(',')
                        .map(str::trim)
                        .filter(|tool| !tool.is_empty())
                    {
                        if !permissions.exclude_tools.iter().any(|known| known == tool) {
                            permissions.exclude_tools.push(tool.to_owned());
                        }
                    }
                }
                "--permission-preset" => {
                    let preset = iter.next().ok_or("--permission-preset needs a preset")?;
                    permissions.preset = Some(match &permissions.preset {
                        Some(earlier) => {
                            combine_permission_flag(PERMISSION_PRESET_FLAG, earlier, preset)?
                        }
                        None => preset.clone(),
                    });
                }
                "--permission" => {
                    let rules = iter.next().ok_or("--permission needs rules")?;
                    permissions.rules = Some(match &permissions.rules {
                        Some(earlier) => {
                            combine_permission_flag(PERMISSION_RULES_FLAG, earlier, rules)?
                        }
                        None => rules.clone(),
                    });
                }
                "--no-mcp" => permissions.no_mcp = true,
                other => return Err(format!("unknown run-lane option: {other}")),
            }
        }
        let identity = identity.ok_or_else(|| {
            "usage: mhc memory run-lane --identity <id> [--cwd <dir>] [--facts-session <file>] \
             [--exclude-tools <a,b>] [--permission-preset <name>] [--permission <rules>] [--no-mcp]"
                .to_string()
        })?;
        Ok(Self {
            identity: identity.to_owned(),
            cwd: lane_cwd,
            facts_session,
            permissions,
        })
    }
}

/// Entry flags that start the memory MCP stdio server.
pub const MCP_ENTRY_FLAGS: &[&str] = &["--memory-mcp", "--omo-memory-mcp"];

const USAGE: &str = "Usage: mhc memory <command>

Commands:
  status                         Memory engine identity, then banks for this directory and their sizes
  run-lane --identity <id> [--cwd <dir>] [--facts-session <file>] [--exclude-tools <a,b>]
           [--permission-preset <name>] [--permission <rules>] [--no-mcp]
                                 Extract facts from a handed-off session file (when given), then
                                 run the identity's reserved reflection run (and any run it queues)
                                 in the foreground; one line per run: id, trigger, outcome. The
                                 lane's model sessions keep the given exclusions and permission mode
  search [--at <iso>] <query>     Recall memories for this directory; --at asks what was
                                 true at that instant, against imported git history
  remember [--global] <text>     Store a memory in this project's bank (or the global bank)
  forget <memory-id>             Permanently delete one memory from this directory's banks
  update <memory-id> [--content <text>] [--importance <0..1>]
                                 Replace a memory's text or importance
  search-sessions [--include-hidden] <query>
                                 Search past session transcripts
  prune                          Drop rows past the retention windows (30d working, 90d episodic)
  import-legacy [--from <dir>] [--dry-run] [--include-people] [--history] [--json]
                                 Import the legacy Markdown memory store (default:
                                 $MAHO_MEMORY_HOME or ~/.omo/memory) into the global bank
  mcp [--bank <name>]            Serve the memory MCP server on stdio
  sync-identities [--json]       Memory identities enabled for sync, with their store paths
  sync-export --identity-key <k> [--since <cursor>] [--json]
                                 Rows of identity <k> changed since <cursor> (all rows when the
                                 cursor is not the store's current one), plus the next cursor
  sync-apply [--identity-key <k>] [--json]
                                 Apply the rows on stdin (a sync-export document or a row array)
                                 under the memory writer lock

Data directory: $MNEMOPI_DATA_DIR, else <agent dir>/memories/mnemopi.
Scoping: $MAHO_MEMORY_SCOPING = per-project-tagged (default) | per-project | global.
Engine store: $MAHO_MEMORY_HOME, else ~/.omo/memory (agents/<identity>/repo).
";

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// `$MNEMOPI_DATA_DIR`, else `<agent dir>/memories/mnemopi`.
pub fn data_dir() -> PathBuf {
    non_empty_env("MNEMOPI_DATA_DIR").map_or_else(
        || {
            PathBuf::from(maho_core::config::get_agent_dir())
                .join("memories")
                .join("mnemopi")
        },
        PathBuf::from,
    )
}

/// The legacy Markdown store: `$MAHO_MEMORY_HOME`, else `~/.omo/memory`.
pub fn legacy_root() -> PathBuf {
    maho_memory::identity_layout::non_text_memory_root().unwrap_or_else(|| {
        default_root(
            non_empty_env("MAHO_MEMORY_HOME").as_deref(),
            &maho_core::config::home_dir_path(),
        )
    })
}

fn scoping() -> Scoping {
    Scoping::from_env()
}

/// The memory extension for this process.
pub fn extension() -> MemoryExtension {
    MemoryExtension {
        scoping: scoping(),
        sessions_dir: Some(PathBuf::from(maho_core::config::get_sessions_dir())),
        ..MemoryExtension::new(data_dir(), legacy_root())
    }
}

fn mcp_config() -> ServerConfig {
    let mut config = ServerConfig::new(data_dir());
    if let Some(bank) = non_empty_env("MNEMOPI_MCP_BANK") {
        config.bank = bank;
    }
    config.session_id = non_empty_env("MNEMOPI_SESSION_ID");
    config
}

/// Serves the memory MCP server on stdin/stdout until EOF.
pub fn run_mcp(args: &[String]) -> Result<(), String> {
    let config = maho_memory::mcp::apply_args(mcp_config(), args)?;
    let stdin = std::io::stdin();
    config
        .serve(stdin.lock(), std::io::stdout().lock())
        .map_err(|error| format!("memory MCP server: {error}"))
}

/// One of [`MCP_ENTRY_FLAGS`]: `--memory-mcp` serves mnemopi, `--omo-memory-mcp` serves the git
/// memory store as the `omo-memory` server.
pub fn run_entry_mcp(flag: &str, args: &[String]) -> Result<(), String> {
    if flag == "--omo-memory-mcp" {
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        return maho_memory::legacy_mcp::run_stdio(args, &cwd);
    }
    run_mcp(args)
}

/// `[--memory-supervisor] --memory-hook <stage> [<message-file>]`, as git hooks in older memory
/// repositories call it: the exit code, or `None` when `argv` is not a hook invocation.
pub fn run_memory_hook(argv: &[String]) -> Option<i32> {
    if !maho_memory::git_hooks::is_hook_invocation(argv) {
        return None;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let run = maho_memory::git_hooks::run_hook(argv, &cwd);
    let mut stderr = std::io::stderr().lock();
    for line in &run.stderr {
        let _unwritable = writeln!(stderr, "{line}");
    }
    Some(run.code)
}

/// The first line worth showing for a hit.
///
/// A message can match on its reasoning or on a tool call's arguments while its visible text is empty, so falling
/// back in that order keeps a real hit from rendering as a blank line.
fn excerpt_of(document: &maho_memory::transcript_search::SearchDocument) -> String {
    let first_line = |value: &serde_json::Value| {
        value
            .as_str()
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .to_string()
    };
    if let Some(content) = &document.content
        && !first_line(content).is_empty()
    {
        return first_line(content);
    }
    if let Some(reasoning) = &document.reasoning {
        let line = reasoning.lines().next().unwrap_or_default();
        if !line.is_empty() {
            return format!("(thinking) {line}");
        }
    }
    if let Some(calls) = &document.tool_calls
        && let Some(call) = calls.first()
    {
        let name = call.name.as_deref().unwrap_or("tool");
        return format!(
            "(call) {name} {}",
            call.arguments.as_deref().unwrap_or_default()
        )
        .trim_end()
        .to_string();
    }
    if let Some(output) = &document.tool_return {
        return format!("(output) {}", first_line(output));
    }
    String::new()
}

fn people_enabled(cwd: &Path) -> bool {
    let view = maho_config::load_native(cwd, &maho_config::process_env()).view;
    maho_memory::extension::people_enabled(&view)
}

fn print(text: &str) {
    maho_core::output_guard::maho_write_stdout(&format!("{}\n", text.trim_end()));
}

/// The flags of a `mhc memory sync-*` command.
#[derive(Default)]
struct SyncArgs {
    identity: Option<String>,
    since: Option<String>,
    json: bool,
}

impl SyncArgs {
    fn parse(command: &str, rest: &[String]) -> Result<Self, String> {
        let mut parsed = Self::default();
        let mut iter = rest.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--json" => parsed.json = true,
                "--identity-key" if command != "sync-identities" => {
                    parsed.identity =
                        Some(iter.next().ok_or("--identity-key needs a key")?.clone());
                }
                "--since" if command == "sync-export" => {
                    parsed.since = Some(iter.next().ok_or("--since needs a cursor")?.clone());
                }
                other => return Err(format!("unknown {command} option: {other}")),
            }
        }
        Ok(parsed)
    }
}

/// `mhc memory sync-identities|sync-export|sync-apply` (memory-engine.md §3.6).
fn run_sync_command(command: &str, rest: &[String], cwd: &Path) -> Result<i32, String> {
    use maho_memory::sync_port;
    let args = SyncArgs::parse(command, rest)?;
    let env: std::collections::BTreeMap<String, String> =
        maho_support::utf8_env().into_iter().collect();
    let root = maho_memory::identity_layout::resolve_memory_root(&env, cwd);
    let ctx = sync_port::SyncContext {
        machine: sync_port::machine_id(&root)?,
        root,
        data_dir: data_dir(),
    };
    let value = match command {
        "sync-identities" => {
            let view = maho_memory::engine::load_engine_view(cwd, &maho_config::process_env());
            let listed = sync_port::identities(&ctx, &view)?;
            if !args.json {
                for entry in &listed.identities {
                    print(&format!("{} {}", entry.identity_key, entry.repo));
                }
                return Ok(0);
            }
            serde_json::to_value(listed)
        }
        "sync-export" => {
            let identity = args.identity.ok_or(
                "usage: mhc memory sync-export --identity-key <k> [--since <cursor>] [--json]",
            )?;
            let exported = sync_port::export(&ctx, &identity, args.since.as_deref())?;
            if !args.json {
                print(&format!(
                    "{} rows{}, cursor {}",
                    exported.rows.len(),
                    if exported.full { " (full)" } else { "" },
                    exported.cursor
                ));
                return Ok(0);
            }
            serde_json::to_value(exported)
        }
        _ => {
            let mut input = String::new();
            std::io::stdin()
                .lock()
                .take(sync_port::MAX_INPUT_BYTES as u64 + 1)
                .read_to_string(&mut input)
                .map_err(|error| format!("reading stdin: {error}"))?;
            let (named, rows) = sync_port::parse_input(&input)?;
            let identity = match (args.identity, named) {
                (Some(flag), Some(named)) if flag != named => {
                    return Err(format!(
                        "--identity-key {flag} does not match the input's identity_key {named}"
                    ));
                }
                (Some(key), _) | (None, Some(key)) => key,
                (None, None) => {
                    return Err(
                        "sync-apply needs --identity-key or an identity_key in the input".into(),
                    );
                }
            };
            let applied = sync_port::apply(&ctx, &identity, rows)?;
            if !args.json {
                print(&format!(
                    "{}: {} of {} rows applied, {} refused, {} conflicts",
                    applied.status,
                    applied.applied,
                    applied.rows,
                    applied.refused.len(),
                    applied.conflicts.len()
                ));
                return Ok(0);
            }
            serde_json::to_value(applied)
        }
    }
    .map_err(|error| error.to_string())?;
    print(&serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?);
    Ok(0)
}

/// `mhc memory ...`; returns the exit code.
pub fn run_memory_command(args: &[String]) -> Result<i32, String> {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let memory = MemoryContext::new(&data_dir(), scoping(), &cwd);
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            print(USAGE);
            Ok(0)
        }
        Some("status") => {
            let view = maho_memory::engine::load_engine_view(&cwd, &maho_config::process_env());
            let env: std::collections::BTreeMap<String, String> =
                maho_support::utf8_env().into_iter().collect();
            let root = maho_memory::identity_layout::resolve_memory_root(&env, &cwd);
            print(&maho_memory::engine::status_line(&root, &view, &cwd));
            let store = maho_memory::engine::MemoryStore::new(
                &root,
                &maho_memory::engine::identity_for(&view, &cwd),
            );
            if store.paths.repo.join(".git").exists() {
                print(&maho_memory::sync_port::status_lines(&store).join("\n"));
            }
            print(&memory.status_text());
            Ok(0)
        }
        Some("sync-export" | "sync-apply" | "sync-identities") => {
            let command = args.first().map(String::as_str).unwrap_or_default();
            run_sync_command(command, rest, &cwd)
        }
        Some("run-lane") => {
            let lane = RunLane::parse(rest, &cwd)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            let lines = runtime.block_on(maho_memory::engine_session::run_lane_command(
                &lane.identity,
                &lane.cwd,
                lane.facts_session.as_deref(),
                lane.permissions,
            ))?;
            for line in lines {
                print(&line);
            }
            Ok(0)
        }
        Some("search") => {
            let mut at: Option<&str> = None;
            let mut terms: Vec<&str> = Vec::new();
            let mut rest_iter = rest.iter().map(String::as_str);
            while let Some(arg) = rest_iter.next() {
                if let Some(value) = arg.strip_prefix("--at=") {
                    at = Some(value);
                } else if arg == "--at" {
                    at = Some(rest_iter.next().ok_or_else(|| {
                        "--at needs an ISO instant, e.g. --at 2026-03-01".to_string()
                    })?);
                } else {
                    terms.push(arg);
                }
            }
            if terms.is_empty() {
                return Err("usage: mhc memory search [--at <iso>] <query>".into());
            }
            let (results, resolved) = memory.recall_at(&terms.join(" "), 10, at)?;
            if results.is_empty() {
                print("No relevant memories found.");
            } else {
                match resolved {
                    Some(instant) => print(&maho_memory::extension::recall_listing_at(
                        &results, &instant,
                    )),
                    None => print(&maho_memory::extension::recall_listing(&results)),
                }
            }
            Ok(0)
        }
        Some("remember") => {
            let global = rest.iter().any(|arg| arg == "--global");
            let text: Vec<&str> = rest
                .iter()
                .map(String::as_str)
                .filter(|arg| *arg != "--global")
                .collect();
            if text.is_empty() {
                return Err("usage: mhc memory remember [--global] <text>".into());
            }
            let id = memory.retain(&text.join(" "), Some("mhc memory remember"), global, "cli")?;
            print(&format!(
                "Stored memory {id} in bank {}.",
                if global {
                    DEFAULT_BANK
                } else {
                    memory.scope().bank.as_str()
                }
            ));
            Ok(0)
        }
        Some("forget") => {
            let id = match rest.first() {
                Some(id) if !id.starts_with("--") => id.as_str(),
                _ => return Err("usage: mhc memory forget <memory-id>".into()),
            };
            match memory.forget(id)? {
                Some(bank) => print(&format!("Deleted memory {id} from bank {bank}.")),
                None => print(&format!("No memory {id} in this directory's banks.")),
            }
            Ok(0)
        }
        Some("update") => {
            let mut id: Option<&str> = None;
            let mut content: Option<&str> = None;
            let mut importance: Option<f64> = None;
            let mut iter = rest.iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--content" => content = Some(iter.next().ok_or("--content needs text")?),
                    "--importance" => {
                        let raw = iter.next().ok_or("--importance needs a number (0..1)")?;
                        let value: f64 = raw.parse().map_err(|_| format!("not a number: {raw}"))?;
                        if !(0.0..=1.0).contains(&value) {
                            return Err(format!("importance must be within 0..=1, got {value}"));
                        }
                        importance = Some(value);
                    }
                    other if id.is_none() && !other.starts_with("--") => id = Some(other),
                    other => return Err(format!("unknown update option: {other}")),
                }
            }
            let Some(id) = id else {
                return Err(
                    "usage: mhc memory update <memory-id> [--content <text>] [--importance <0..1>]"
                        .into(),
                );
            };
            if content.is_none() && importance.is_none() {
                return Err("nothing to change: pass --content and/or --importance".into());
            }
            match memory.update(id, content, importance)? {
                Some(bank) => print(&format!("Updated memory {id} in bank {bank}.")),
                None => print(&format!("No memory {id} in this directory's banks.")),
            }
            Ok(0)
        }
        Some("import-legacy") => {
            let mut options = ImportOptions {
                root: legacy_root(),
                include_people: people_enabled(&cwd),
                dry_run: false,
                history: false,
            };
            let mut json = false;
            let mut iter = rest.iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--from" => {
                        options.root = PathBuf::from(iter.next().ok_or("--from needs a directory")?)
                    }
                    "--dry-run" => options.dry_run = true,
                    "--include-people" => options.include_people = true,
                    "--history" => options.history = true,
                    "--json" => json = true,
                    other => return Err(format!("unknown import-legacy option: {other}")),
                }
            }
            let store = memory.open(DEFAULT_BANK)?;
            let report = import(&store, &options)?;
            if json {
                print(&serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?);
            } else {
                print(&report.text());
            }
            Ok(0)
        }
        Some("search-sessions") => {
            let include_hidden = rest.iter().any(|arg| arg == "--include-hidden");
            let query: Vec<&str> = rest
                .iter()
                .map(String::as_str)
                .filter(|arg| *arg != "--include-hidden")
                .collect();
            if query.is_empty() {
                return Err("usage: mhc memory search-sessions [--include-hidden] <query>".into());
            }
            let provider = maho_memory::session_provider::SessionProvider::new(
                maho_memory::session_provider::SessionProviderOptions {
                    sessions_dir: PathBuf::from(maho_core::config::get_sessions_dir()),
                    excluded_dirs: None,
                    hidden_marker_file: Some(".hidden".into()),
                    is_hidden: None,
                },
            );
            let results = maho_memory::transcript_search::search_transcripts(
                &provider,
                &query.join(" "),
                &maho_memory::transcript_search::SearchOptions {
                    limit: Some(10),
                    include_hidden: include_hidden.then_some(true),
                    ..Default::default()
                },
            );
            if results.is_empty() {
                print("No matching sessions found.");
            } else {
                print(&format!("Found {} matching messages:", results.len()));
                for result in &results {
                    print(&format!(
                        "- [{}] {} ({})",
                        result.conversation_id,
                        excerpt_of(&result.document),
                        result.created_at
                    ));
                }
            }
            Ok(0)
        }
        Some("prune") => {
            let reports = memory.prune(&maho_memory::retention::RetentionPolicy::default())?;
            if reports.is_empty() {
                print("Nothing to prune.");
            } else {
                for (bank, report) in &reports {
                    print(&format!(
                        "{bank}: {} working, {} episodic dropped",
                        report.working, report.episodic
                    ));
                }
            }
            Ok(0)
        }
        Some("mcp") => run_mcp(rest).map(|()| 0),
        Some(other) => Err(format!(
            "unknown memory command '{other}' (see `mhc memory --help`)"
        )),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mcp_entry_flags_include_the_legacy_name() {
        assert!(super::MCP_ENTRY_FLAGS.contains(&"--omo-memory-mcp"));
        assert!(super::MCP_ENTRY_FLAGS.contains(&"--memory-mcp"));
    }

    #[test]
    fn usage_names_every_command() {
        for command in [
            "status",
            "run-lane",
            "search",
            "remember",
            "prune",
            "import-legacy",
            "mcp",
        ] {
            assert!(super::USAGE.contains(command));
        }
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// The detached lane gets the launching session's exclusions and permission mode and hands
    /// them on as they came.
    #[test]
    fn run_lane_forwards_the_exclusions_and_permission_mode() {
        let lane = super::RunLane::parse(
            &strings(&[
                "--identity",
                "proj-12345678",
                "--exclude-tools",
                "computer,computer_*,computer",
                "--permission-preset",
                "read-only",
                "--permission",
                "bash=deny",
                "--no-mcp",
            ]),
            std::path::Path::new("/p"),
        )
        .expect("parsed");
        assert_eq!(lane.identity, "proj-12345678");
        assert_eq!(lane.cwd, std::path::PathBuf::from("/p"));
        assert_eq!(
            lane.permissions,
            maho_ext_api::ChildPermissions {
                preset: Some("read-only".to_owned()),
                rules: Some("bash=deny".to_owned()),
                exclude_tools: vec!["computer".to_owned(), "computer_*".to_owned()],
                no_mcp: true,
                ..maho_ext_api::ChildPermissions::default()
            }
        );
    }

    #[test]
    fn run_lane_without_permission_flags_carries_none() {
        let lane = super::RunLane::parse(
            &strings(&["--identity", "proj-12345678", "--cwd", "/q"]),
            std::path::Path::new("/p"),
        )
        .expect("parsed");
        assert_eq!(lane.cwd, std::path::PathBuf::from("/q"));
        assert_eq!(lane.permissions, maho_ext_api::ChildPermissions::default());
        let missing = strings(&["--identity", "x", "--exclude-tools"]);
        assert!(super::RunLane::parse(&missing, std::path::Path::new("/p")).is_err());

        let repeated = |later| {
            let args = [
                "--identity",
                "p",
                "--permission",
                "bash=deny",
                "--permission",
                later,
            ];
            super::RunLane::parse(&strings(&args), std::path::Path::new("/p"))
        };
        let lane = repeated("edit=deny").expect("parsed");
        assert_eq!(
            lane.permissions.rules.as_deref(),
            Some("bash=deny,edit=deny")
        );
        assert!(repeated("bash=allow").is_err());
    }
}
