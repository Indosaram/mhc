//! agy's MCP tools over the MCP tools mhc registers, and the prompt section that lists them.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use maho_ext_api::ToolInfo;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    host::{Host, Reply},
    tasks::Tasks,
};

pub const MCP_TOOLS: [&str; 3] = ["call_mcp_tool", "list_resources", "read_resource"];

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Call {
    server_name: String,
    tool_name: String,
    arguments: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Resource {
    #[serde(default)]
    server_name: String,
    #[serde(default)]
    uri: String,
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))
}

/// The tools of each server. mhc labels an MCP tool `server/tool`.
pub fn servers(tools: Vec<ToolInfo>) -> Servers {
    let mut servers = BTreeMap::<String, Vec<_>>::new();
    for tool in tools {
        if tool.name.starts_with("mcp_")
            && let Some((server, name)) = tool.label.split_once('/')
        {
            let (server, name) = (server.to_owned(), name.to_owned());
            servers.entry(server).or_default().push((name, tool));
        }
    }
    servers
}

pub type Servers = BTreeMap<String, Vec<(String, ToolInfo)>>;

pub async fn call_mcp_tool(host: &Host, servers: &Servers, args: Value) -> Result<Reply, String> {
    let call: Call = parse(args)?;
    let tool = servers
        .get(&call.server_name)
        .and_then(|tools| tools.iter().find(|(name, _)| *name == call.tool_name))
        .ok_or_else(|| {
            format!(
                "declaring permissions: model output error: invalid tool call error (invalid_args) tool {} is not enabled for server {}",
                call.tool_name, call.server_name
            )
        })?;
    host.call(&tool.1.name, call.arguments).await
}

pub async fn list_resources(
    host: &Host,
    tasks: &Tasks,
    servers: &Servers,
    args: Value,
) -> Result<Reply, String> {
    let server = parse::<Resource>(args)?.server_name;
    check_server(servers, &server)?;
    let listed = host
        .data(
            "mcp_list_resources",
            json!({"server": server, "structured": true}),
        )
        .await?;
    let rows: Vec<String> = records(&listed["resources"])
        .iter()
        .map(|resource| {
            object(["uri", "name", "description", "mimeType"].map(|key| {
                let value = &resource[key];
                (key, value.is_string().then(|| value.to_string()))
            }))
        })
        .collect();
    Ok(Reply::text(if rows.is_empty() {
        format!("MCP server {server} does not have any resources")
    } else {
        tasks.bounded(&format!("[{}]", rows.join(",\n")))
    }))
}

pub async fn read_resource(
    host: &Host,
    tasks: &Tasks,
    servers: &Servers,
    args: Value,
) -> Result<Reply, String> {
    let Resource { server_name, uri } = parse(args)?;
    check_server(servers, &server_name)?;
    let read = host
        .data(
            "mcp_read_resource",
            json!({"server": server_name, "uri": uri, "structured": true}),
        )
        .await
        .map_err(|error| {
            let cause = SERVER_ERROR.replace(&error, "");
            format!("failed to read resource {uri}: calling \"resources/read\": {cause}")
        })?;
    let mut rows = Vec::new();
    for (index, content) in records(&read["contents"]).iter().enumerate() {
        let (text, mime) = match content["blob"].as_str() {
            Some(blob) => {
                let path = offload(&tasks.dir(), index, blob)?;
                let note = format!("[Resource offloaded to file://{}]", path.display());
                (json!(note), json!("text/plain"))
            }
            None => (content["text"].clone(), content["mimeType"].clone()),
        };
        let body = object([
            ("text", Some(text.to_string())),
            ("mimeType", mime.is_string().then(|| mime.to_string())),
        ]);
        rows.push(object([
            ("uri", Some(content["uri"].to_string())),
            ("text", Some(body)),
        ]));
    }
    Ok(Reply::text(
        tasks.bounded(&format!("[{}]", rows.join(",\n"))),
    ))
}

/// What mhc puts before the server's own words.
static SERVER_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Failed to read MCP resource .*?: (?:MCP error -?\d+: )?")
        .expect("literal pattern")
});

fn check_server(servers: &Servers, server: &str) -> Result<(), String> {
    if servers.contains_key(server) {
        return Ok(());
    }
    Err(format!("server {server} is not allowed in this context"))
}

fn records(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// A JSON object spaced as agy prints it, of the fields that have a value.
fn object<const N: usize>(fields: [(&str, Option<String>); N]) -> String {
    let fields: Vec<String> = fields
        .into_iter()
        .filter_map(|(key, value)| Some(format!("\"{key}\":{}", value?)))
        .collect();
    format!("{{{}}}", fields.join(", "))
}

/// Saves a binary resource in a step directory of its own.
fn offload(artifacts: &Path, index: usize, blob: &str) -> Result<PathBuf, String> {
    let failed = |error: std::io::Error| format!("failed to save the resource: {error}");
    let bytes = STANDARD
        .decode(blob)
        .map_err(|error| format!("failed to decode the resource: {error}"))?;
    let steps = artifacts.join(".system_generated").join("steps");
    std::fs::create_dir_all(&steps).map_err(failed)?;
    let mut step = 1;
    let directory = loop {
        let directory = steps.join(step.to_string());
        match std::fs::create_dir(&directory) {
            Ok(()) => break directory,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => step += 1,
            Err(error) => return Err(failed(error)),
        }
    };
    let path = directory.join(format!("resource_{index}"));
    std::fs::write(&path, bytes).map_err(failed)?;
    Ok(path)
}

/// Writes each tool's schema where the section says it is, and returns the section.
pub fn section(root: &Path, servers: &Servers) -> Option<String> {
    if servers.is_empty() {
        return None;
    }
    let mut text = format!(
        "\n\n<mcp_servers>\nEach MCP server has a directory `{}/<serverName>` containing tool schemas (`<toolName>.json`).\nThe following MCP servers and their available tools are listed below, following this format:\n```\n# <serverName>\nEager:\n<toolName>\nLazy:\n<toolName>\n```",
        root.display()
    );
    for (server, tools) in servers {
        let directory = root.join(server);
        std::fs::create_dir_all(&directory).ok()?;
        text.push_str(&format!("\n# {server}\nLazy:"));
        for (name, tool) in tools {
            let schema = json!({
                "name": name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
            .to_string();
            let path = directory.join(format!("{name}.json"));
            if std::fs::read_to_string(&path).ok().as_deref() != Some(schema.as_str()) {
                std::fs::write(&path, schema).ok()?;
            }
            text.push_str(&format!("\n{name}"));
        }
    }
    text.push_str("\n</mcp_servers>");
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_spaced_as_agy_prints_them_without_missing_fields() {
        assert_eq!(
            object([
                ("uri", Some("\"a://b\"".into())),
                ("name", None),
                ("text", Some(object([("text", Some("\"x\"".into()))]))),
            ]),
            r#"{"uri":"a://b", "text":{"text":"x"}}"#
        );
    }

    #[test]
    fn a_server_error_keeps_only_the_servers_words() {
        for error in [
            "Failed to read MCP resource a://b: MCP error -32002: Resource not found",
            "Failed to read MCP resource a://b: Resource not found",
        ] {
            assert_eq!(SERVER_ERROR.replace(error, ""), "Resource not found");
        }
    }
}
