//! `search_web`: mhc's web search behind agy's arguments and result wording.

use maho_ext_api::ContentBlock;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::Host;

#[derive(Deserialize)]
struct Args {
    query: String,
    domain: Option<String>,
}

pub async fn search_web(host: &Host, args: Value) -> Result<String, String> {
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))?;
    // agy only recommends the domain to the search, so it goes into the query and filters nothing.
    let query = match args.domain.as_deref().map(str::trim) {
        Some(domain) if !domain.is_empty() => format!("{} {domain}", args.query),
        _ => args.query.clone(),
    };
    let reply = host.call("web_search", json!({"query": query})).await?;
    let summary = reply
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(format!(
        "The search for \"{}\" returned the following summary:\n{}",
        args.query,
        summary.trim()
    ))
}
