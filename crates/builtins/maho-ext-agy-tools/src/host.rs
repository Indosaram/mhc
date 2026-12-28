//! What an agy tool needs from the session: running mhc's own tools and shaping agy replies.

use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{ContentBlock, ExecuteToolOptions, ExtensionRuntime};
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
        Ok(Reply {
            content: result.content,
        })
    }
}
