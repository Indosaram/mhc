//! What an agy tool needs from the session: running mhc's own tools and shaping agy replies.

use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{AgentToolResult, ContentBlock, ExecuteToolOptions, ExtensionRuntime};
use serde_json::Value;

pub struct Reply {
    pub content: Vec<ContentBlock>,
}

impl Reply {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::text(text.into())],
        }
    }
}

pub struct Host {
    pub runtime: ExtensionRuntime,
    pub signal: Option<AbortSignal>,
}

impl Host {
    /// Runs one of mhc's tools as a nested call; a refusal or a failed result is an error.
    pub async fn call(&self, name: &str, params: Value) -> Result<Reply, String> {
        Ok(Reply {
            content: self.execute(name, params).await?.content,
        })
    }

    /// The same, for a tool that also has its result as data.
    pub async fn data(&self, name: &str, params: Value) -> Result<Value, String> {
        self.execute(name, params)
            .await?
            .structured_content
            .ok_or_else(|| format!("{name} returned no data"))
    }

    async fn execute(&self, name: &str, params: Value) -> Result<AgentToolResult, String> {
        let actions = self
            .runtime
            .session_actions()
            .map_err(|error| error.message)?;
        let result = actions
            .execute_tool(
                name,
                params,
                ExecuteToolOptions {
                    signal: self.signal.clone(),
                    ..Default::default()
                },
            )
            .await
            .map_err(|error| error.message)?;
        if result.is_error == Some(true) {
            return Err(result
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"));
        }
        Ok(result)
    }
}
