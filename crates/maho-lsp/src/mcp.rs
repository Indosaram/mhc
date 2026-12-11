//! `mhc-lsp mcp`: the six LSP tools served as an MCP server over stdio (newline-delimited
//! JSON-RPC 2.0). Tool names and input schemas are the ones the in-process extension registers.
//!
//! The installed `lsp-daemon` copy of the binary is the same program under another name: with no
//! argument it serves MCP, and `daemon` starts the shared mux daemon (`serve`).

use crate::config::ConfigPaths;
use crate::manager::{LspManager, LspManagerOptions, default_daemon_mode};
use crate::tools::{LspTools, call_tool, tool_schemas};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// `serverInfo.name` in the `initialize` reply.
pub const SERVER_NAME: &str = "mhc-lsp";
/// File stem of the legacy alias binary.
pub const ALIAS_NAME: &str = "lsp-daemon";
pub const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;

/// Arguments as `mhc-lsp` understands them. Under the alias name no argument means `mcp` and
/// `daemon` means `serve` on the default socket; under any other name they pass through.
pub fn alias_args(program_stem: &str, args: Vec<String>) -> Vec<String> {
    if !program_stem.eq_ignore_ascii_case(ALIAS_NAME) {
        return args;
    }
    match args.first().map(String::as_str) {
        None => vec!["mcp".to_owned()],
        Some("daemon") => vec!["serve".to_owned()],
        Some(_) => args,
    }
}

/// File stem of `program` (`argv[0]`), e.g. `lsp-daemon` for `/opt/mhc/lsp-daemon.exe`.
pub fn program_stem(program: &str) -> String {
    Path::new(program)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Variables that move mhc's agent directory, in the order mhc reads them.
const AGENT_DIR_VARIABLES: [&str; 4] = [
    "MAHO_CODING_AGENT_DIR",
    "SENPI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_DIR",
    "OMO_CODING_AGENT_DIR",
];

/// The agent directory the in-process extension uses: the first of [`AGENT_DIR_VARIABLES`] that
/// is set (a leading `~` stands for `home`; a set but empty value means the default), else
/// `<home>/.omo/agent`. `lookup` reads one environment variable.
pub fn agent_dir(lookup: impl Fn(&str) -> Option<String>, home: Option<&Path>) -> Option<PathBuf> {
    let configured = AGENT_DIR_VARIABLES
        .iter()
        .find_map(|name| lookup(name))
        .filter(|value| !value.is_empty());
    match configured {
        Some(value) if value == "~" => home.map(Path::to_path_buf),
        Some(value) => match value
            .strip_prefix("~/")
            .or_else(|| value.strip_prefix("~\\"))
        {
            Some(rest) => home.map(|home| home.join(rest)),
            None => Some(PathBuf::from(value)),
        },
        None => home.map(|home| home.join(".omo").join("agent")),
    }
}

/// The tool host behind the MCP server.
pub struct McpServer {
    tools: LspTools,
    cwd: PathBuf,
}

impl McpServer {
    pub fn new(tools: LspTools, cwd: PathBuf) -> Self {
        Self { tools, cwd }
    }

    /// The process working directory as project root, the user `lsp-client.json` files the
    /// extension reads, and the same daemon choice as the extension. The MCP client gives no
    /// word on project trust, so the project counts as untrusted: its config can only disable
    /// servers, and its `node_modules/.bin` is not searched.
    pub fn from_env() -> std::io::Result<Self> {
        let cwd = std::env::current_dir()?;
        let home =
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
        let agent_dir = agent_dir(|name| std::env::var(name).ok(), home.as_deref());
        let config = ConfigPaths::standard(&cwd, agent_dir.as_deref(), home.as_deref());
        let manager = LspManager::new(LspManagerOptions {
            daemon: default_daemon_mode(),
            ..LspManagerOptions::default()
        });
        Ok(Self::new(LspTools::new(manager, config), cwd))
    }

    /// Stops every language server this process started.
    pub async fn shutdown(&self) {
        self.tools.manager.stop_all().await;
    }

    async fn call(&self, name: &str, arguments: &Value) -> Value {
        let (text, is_error) = match call_tool(&self.tools, &self.cwd, name, arguments).await {
            // A lookup or install problem comes back as output carrying an error kind.
            Ok(output) => {
                let failed = output.details.get("errorKind").is_some();
                (output.text, failed)
            }
            Err(error) => (error.to_string(), true),
        };
        json!({"content": [{"type": "text", "text": text}], "isError": is_error})
    }

    /// Handles one input line; `None` when nothing is written back (notifications, blank lines).
    pub async fn handle_line(&self, line: &str) -> Option<Value> {
        let text = line.trim();
        if text.is_empty() {
            return None;
        }
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return Some(error_reply(
                Value::Null,
                PARSE_ERROR,
                "Parse error: the line is not valid JSON",
            ));
        };
        let Some(object) = message.as_object() else {
            return Some(error_reply(
                Value::Null,
                INVALID_REQUEST,
                "Invalid request: expected a JSON object",
            ));
        };
        let id = object.get("id").cloned();
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return id
                .filter(|_| !object.contains_key("result") && !object.contains_key("error"))
                .map(|id| error_reply(id, INVALID_REQUEST, "Invalid request: missing method"));
        };
        let id = id?;
        let params = object.get("params");
        let reply = match method {
            "initialize" => {
                let version = params
                    .and_then(|params| params.get("protocolVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_PROTOCOL_VERSION);
                ok_reply(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
                    }),
                )
            }
            "ping" => ok_reply(id, json!({})),
            "tools/list" => ok_reply(id, json!({"tools": tool_list()})),
            "tools/call" => match params
                .and_then(|params| params.get("name"))
                .and_then(Value::as_str)
            {
                Some(name) if !name.is_empty() => {
                    let arguments = params
                        .and_then(|params| params.get("arguments"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    ok_reply(id, self.call(name, &arguments).await)
                }
                _ => error_reply(id, INVALID_PARAMS, "Invalid params: `name` is required"),
            },
            other => error_reply(id, METHOD_NOT_FOUND, &format!("Method not found: {other}")),
        };
        Some(reply)
    }
}

/// The `tools/list` entries: name, description and input schema of each LSP tool.
pub fn tool_list() -> Vec<Value> {
    tool_schemas()
        .into_iter()
        .map(|schema| {
            json!({
                "name": schema.name,
                "description": schema.description,
                "inputSchema": schema.parameters,
            })
        })
        .collect()
}

fn ok_reply(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Serves requests until end of input, then stops the language servers.
pub async fn serve<R, W>(server: &McpServer, mut input: R, mut output: W) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = String::new();
    let result = loop {
        line.clear();
        match input.read_line(&mut line).await {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(error) => break Err(error),
        }
        if let Some(reply) = server.handle_line(&line).await {
            let mut bytes = serde_json::to_vec(&reply).map_err(std::io::Error::other)?;
            bytes.push(b'\n');
            if let Err(error) = output.write_all(&bytes).await {
                break Err(error);
            }
            if let Err(error) = output.flush().await {
                break Err(error);
            }
        }
    };
    server.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(dir: &Path) -> McpServer {
        McpServer::new(
            LspTools::new(LspManager::new(Default::default()), ConfigPaths::default()),
            dir.to_path_buf(),
        )
    }

    #[test]
    fn given_the_alias_name_when_resolving_arguments_then_the_old_defaults_apply() {
        assert_eq!(alias_args("lsp-daemon", vec![]), ["mcp"]);
        assert_eq!(alias_args("lsp-daemon", vec!["mcp".into()]), ["mcp"]);
        assert_eq!(alias_args("lsp-daemon", vec!["daemon".into()]), ["serve"]);
        assert!(alias_args("mhc-lsp", vec![]).is_empty());
        assert_eq!(program_stem("/opt/mhc/lsp-daemon.exe"), "lsp-daemon");
    }

    fn agent_dir_with(vars: &[(&str, &str)]) -> Option<PathBuf> {
        agent_dir(
            |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            },
            Some(Path::new("/h")),
        )
    }

    // RevTools #10: `mhc-lsp mcp` reads the same user config as the extension, which follows
    // `MAHO_CODING_AGENT_DIR` and its legacy spellings.
    #[test]
    fn given_an_agent_dir_variable_when_resolving_then_the_mcp_server_follows_it() {
        assert_eq!(
            agent_dir_with(&[("MAHO_CODING_AGENT_DIR", "/custom/agent")]),
            Some(PathBuf::from("/custom/agent"))
        );
        assert_eq!(
            agent_dir_with(&[("OMO_CODING_AGENT_DIR", "~/elsewhere")]),
            Some(PathBuf::from("/h/elsewhere"))
        );
        assert_eq!(
            agent_dir_with(&[
                ("SENPI_CODING_AGENT_DIR", "/senpi"),
                ("MAHO_CODING_AGENT_DIR", "/maho")
            ]),
            Some(PathBuf::from("/maho"))
        );
        assert_eq!(
            agent_dir_with(&[
                ("MAHO_CODING_AGENT_DIR", ""),
                ("SENPI_CODING_AGENT_DIR", "/senpi")
            ]),
            Some(PathBuf::from("/h/.omo/agent"))
        );
        assert_eq!(agent_dir_with(&[]), Some(PathBuf::from("/h/.omo/agent")));
    }

    #[tokio::test]
    async fn given_tools_list_when_handled_then_the_six_tools_are_listed() {
        let dir = tempfile::tempdir().expect("dir");
        let reply = server(dir.path())
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .await
            .expect("reply");
        let names: Vec<&str> = reply["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names,
            [
                "lsp_diagnostics",
                "lsp_goto_definition",
                "lsp_find_references",
                "lsp_symbols",
                "lsp_prepare_rename",
                "lsp_rename"
            ]
        );
        assert_eq!(reply["result"]["tools"][0]["inputSchema"]["type"], "object");
    }

    #[tokio::test]
    async fn given_a_notification_or_unknown_method_when_handled_then_only_requests_get_replies() {
        let dir = tempfile::tempdir().expect("dir");
        let server = server(dir.path());
        assert!(
            server
                .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#)
            .await
            .expect("reply");
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
    }
}
