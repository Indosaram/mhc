//! `generate_image`, which only the image generator and subagents that may write are offered: agy's
//! arguments and reply over mhc's image generation.

use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{ContentBlock, ExtensionContext};
use maho_ext_imagegen::params::DEFAULT_IMAGE_MODEL;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tasks::Tasks;

const WIDELY_SERVED_MODEL: &str = "gpt-image-2";

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Args {
    prompt: String,
    image_name: String,
    #[serde(default)]
    image_paths: Vec<String>,
    aspect_ratio: Option<String>,
}

fn size(aspect_ratio: Option<&str>) -> Result<&'static str, String> {
    Ok(match aspect_ratio.unwrap_or("1:1") {
        "1:1" => "1024x1024",
        "2:3" => "1024x1536",
        "3:2" => "1536x1024",
        "3:4" => "1152x1536",
        "4:3" => "1536x1152",
        "9:16" => "1152x2048",
        "16:9" => "2048x1152",
        other => return Err(format!("unsupported aspect ratio {other:?}")),
    })
}

/// One attempt; the reply's text says why nothing was saved.
async fn paint(
    call_id: &str,
    params: &Value,
    signal: Option<AbortSignal>,
    ctx: &ExtensionContext,
) -> Result<String, String> {
    let result = maho_ext_imagegen::tool::execute_image(call_id, params, signal, ctx)
        .await
        .map_err(|error| error.message)?;
    Ok(result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

pub async fn generate_image(
    call_id: &str,
    tasks: &Tasks,
    ctx: &ExtensionContext,
    signal: Option<AbortSignal>,
    args: Value,
) -> Result<String, String> {
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))?;
    let stem = maho_ext_imagegen::paths::sanitize_image_stem(&args.image_name);
    let target = tasks.dir().join(format!(
        "{stem}_{}.png",
        jiff::Timestamp::now().as_millisecond()
    ));
    std::fs::create_dir_all(tasks.dir())
        .map_err(|error| format!("failed to write image to file: {error}"))?;
    let mut params = json!({
        "prompt": args.prompt,
        "size": size(args.aspect_ratio.as_deref())?,
        "output_path": target,
    });
    if !args.image_paths.is_empty() {
        params["reference_image_paths"] = json!(args.image_paths);
    }
    let mut text = paint(call_id, &params, signal.clone(), ctx).await?;
    // agy's tool has no model to choose, so an endpoint that lacks the newest one gets the older.
    if text.contains(&format!("{DEFAULT_IMAGE_MODEL} is not supported")) {
        params["model"] = json!(WIDELY_SERVED_MODEL);
        text = paint(call_id, &params, signal, ctx).await?;
    }
    // The provider may have answered in another format, which changes the extension.
    let saved = ["png", "jpg", "jpeg", "webp"]
        .iter()
        .map(|extension| target.with_extension(extension))
        .find(|path| path.is_file());
    match saved {
        Some(path) => Ok(format!("Generated image is saved at {}", path.display())),
        None => Err(text),
    }
}
