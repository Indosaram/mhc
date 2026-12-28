//! agy's MCP tools over the MCP tools mhc registers, and the prompt section that lists them.

use std::{collections::BTreeMap, path::Path};

use maho_ext_api::ToolInfo;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, Reply};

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

pub async fn list_resources(host: &Host, servers: &Servers, args: Value) -> Result<Reply, String> {
    let server = parse::<Resource>(args)?.server_name;
    if !servers.contains_key(&server) {
        return Err(format!("server {server} is not allowed in this context"));
    }
    let reply = host
        .call("mcp_list_resources", json!({"server": server}))
        .await?;
    let empty = matches!(reply.content.first(), Some(maho_ext_api::ContentBlock::Text(text))
        if text.text == "No MCP resources available.");
    Ok(if empty {
        Reply::text(format!("MCP server {server} does not have any resources"))
    } else {
        reply
    })
}

pub async fn read_resource(host: &Host, servers: &Servers, args: Value) -> Result<Reply, String> {
    let Resource { server_name, uri } = parse(args)?;
    if !servers.contains_key(&server_name) {
        return Err(format!(
            "server {server_name} is not allowed in this context"
        ));
    }
    host.call(
        "mcp_read_resource",
        json!({"server": server_name, "uri": uri}),
    )
    .await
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
