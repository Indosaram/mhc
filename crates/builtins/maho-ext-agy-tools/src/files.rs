//! `read_file`, `write_file` and `edit_file`. Every access goes through mhc's own `read` and
//! `write` tools, so permission prompts, rules and hooks see it.

use std::path::Path;

use maho_ext_api::{ContentBlock, ExtensionContext};
use serde::Deserialize;
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};

use crate::{
    edit::{self, Edit},
    host::{Host, Reply},
    media::{self, Kind, Options},
    read,
    review::Review,
    review_view,
};

const MAX_READ_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ReadArgs {
    path: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
    byte_offset: Option<i64>,
    #[serde(flatten)]
    media: Options,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WriteArgs {
    path: String,
    content: String,
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    append: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EditArgs {
    path: String,
    target: Option<String>,
    replacement: Option<String>,
    edits: Option<Vec<Edit>>,
}

pub async fn read_file(host: &Host, ctx: &ExtensionContext, args: Value) -> Result<Reply, String> {
    let args: ReadArgs = parse(args)?;
    let metadata = match tokio::fs::metadata(&args.path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("file does not exist".into());
        }
        Err(error) => return Err(format!("failed to access file: {error}")),
    };
    if metadata.is_dir() {
        return Err("path is a directory, not a file".into());
    }
    if !metadata.is_file() {
        return Err("path is a device, pipe, or socket, not a standard file".into());
    }
    if metadata.len() > MAX_READ_BYTES {
        return Err(format!(
            "cannot read {:?}: file size ({} bytes / {:.1} MB) exceeds the 100 MB limit",
            args.path,
            metadata.len(),
            metadata.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let admitted = host
        .call("read", json!({"path": args.path, "limit": 1}))
        .await?;
    let bytes = tokio::fs::read(&args.path)
        .await
        .map_err(|error| format!("failed to read file: {error}"))?;
    let media = media::detect(&args.path, &bytes);
    args.media.check(&args.path, media)?;
    if let Some((kind, mime)) = media {
        if args.start_line.is_some() || args.end_line.is_some() || args.byte_offset.is_some() {
            return Err(format!(
                "StartLine, EndLine, and ByteOffset are only valid for text-based files, but {:?} is a binary file ({mime})",
                args.path
            ));
        }
        let mut content = media::read(
            Path::new(&args.path),
            (kind, mime),
            args.media,
            ctx,
            host.signal.as_ref(),
        )
        .await?;
        if kind == Kind::Image {
            // mhc's reader has already sized the picture for the model.
            content.extend(
                admitted
                    .content
                    .into_iter()
                    .filter(|block| matches!(block, ContentBlock::Image(_))),
            );
        }
        return Ok(Reply { content });
    }
    let offset = usize::try_from(args.byte_offset.unwrap_or(0)).map_err(|_| {
        format!(
            "invalid ByteOffset {}: must be non-negative",
            args.byte_offset.unwrap_or(0)
        )
    })?;
    let text = String::from_utf8(bytes).map_err(|error| {
        format!(
            "file {:?} appears to be a binary file ({} bytes) and cannot be read as text",
            args.path,
            error.as_bytes().len()
        )
    })?;
    let body = read::read_text(&text, args.start_line, args.end_line, offset)?;
    Ok(with_notes(body, admitted))
}

/// What the model says about a file of the artifact directory.
struct Artifact<'a> {
    path: &'a str,
    metadata: &'a Value,
}

impl<'a> Artifact<'a> {
    /// `None` without metadata; blank metadata counts as none.
    fn of(args: &'a Value, artifacts: &Path) -> Result<Option<Self>, String> {
        let path = args["Path"].as_str().unwrap_or_default();
        let metadata = &args["ArtifactMetadata"];
        if metadata["Summary"]
            .as_str()
            .is_none_or(|summary| summary.trim().is_empty())
        {
            return Ok(None);
        }
        if !Path::new(path).starts_with(artifacts) {
            return Err(format!(
                "ArtifactMetadata was provided but {path} is not a valid artifact path; artifacts must be in {}/",
                artifacts.display()
            ));
        }
        Ok(Some(Self { path, metadata }))
    }

    /// Keeps the metadata beside the file, as agy does.
    async fn save(&self) -> Result<(), String> {
        let record = json!({
            "summary": self.metadata["Summary"],
            "updatedAt": jiff::Timestamp::now().to_string(),
            "requestFeedback": self.metadata["RequestFeedback"],
            "userFacing": self.metadata["UserFacing"],
        });
        tokio::fs::write(
            format!("{}.metadata.json", self.path),
            format!("{record:#}"),
        )
        .await
        .map_err(|error| format!("failed to write artifact metadata: {error}"))
    }
}

/// `write_file` and `edit_file`, with what they say about an artifact.
pub async fn change(
    host: &Host,
    ctx: &ExtensionContext,
    artifacts: &Path,
    args: Value,
    creates: bool,
) -> Result<Reply, String> {
    let artifact = Artifact::of(&args, artifacts)?;
    let reply = if creates {
        write_file(host, args.clone()).await?
    } else {
        edit_file(host, args.clone()).await?
    };
    if let Some(artifact) = artifact {
        artifact.save().await?;
        Review::of(artifacts)
            .and_then(|mut review| review.written(Path::new(artifact.path)))
            .map_err(|error| format!("failed to record the artifact: {error}"))?;
        review_view::show_waiting(ctx, artifacts);
    }
    Ok(reply)
}

async fn write_file(host: &Host, args: Value) -> Result<Reply, String> {
    let args: WriteArgs = parse(args)?;
    if args.overwrite && args.append {
        return Err("Overwrite and Append cannot both be true".into());
    }
    let existing = match tokio::fs::read(&args.path).await {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("failed to read file: {error}")),
    };
    let content = match existing {
        Some(_) if !args.overwrite && !args.append => {
            return Err("file already exists and overwrite is false".into());
        }
        Some(bytes) if args.append => utf8(&args.path, bytes)? + &args.content,
        _ => args.content,
    };
    let written = host
        .call("write", json!({"path": args.path, "content": content}))
        .await?;
    Ok(with_notes("Created file.".into(), written))
}

async fn edit_file(host: &Host, args: Value) -> Result<Reply, String> {
    let args: EditArgs = parse(args)?;
    if !Path::new(&args.path).exists() {
        return Err("file does not exist".into());
    }
    let bytes = tokio::fs::read(&args.path)
        .await
        .map_err(|error| format!("failed to read file: {error}"))?;
    let before = utf8(&args.path, bytes)?;
    let (edited, batch) = match (args.edits, args.target, args.replacement) {
        (Some(edits), None, None) => (edit::apply_all(&before, &edits)?, Some(edits.len())),
        (None, Some(target), Some(replacement)) => (
            edit::apply_single(
                &before,
                &Edit {
                    target,
                    replacement,
                },
            )?,
            None,
        ),
        _ => return Err("set either Edits or Target and Replacement, not both".into()),
    };
    let (mut added, mut removed) = (0, 0);
    for change in TextDiff::from_lines(&before, &edited.content).iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    let written = host
        .call(
            "write",
            json!({"path": args.path, "content": edited.content}),
        )
        .await?;
    let summary = match batch {
        Some(edits) => edit::batch_summary(&args.path, edits, &edited, added, removed),
        None => edit::single_summary(&args.path, &edited, added, removed),
    };
    Ok(with_notes(summary, written))
}

/// An agy reply followed by what rules and hooks added to the result of mhc's own tool.
fn with_notes(text: String, own: Reply) -> Reply {
    let mut content = vec![ContentBlock::text(text)];
    content.extend(own.content.into_iter().skip(1).filter(|block| {
        // Not a note: where mhc's reader stopped after the one line it was asked for.
        !matches!(block, ContentBlock::Text(text) if text.text.trim_end().ends_with("to continue.]"))
    }));
    Reply { content }
}

fn utf8(path: &str, bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes)
        .map_err(|_| format!("file {path:?} appears to be a binary file and cannot be edited"))
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_is_refused_outside_the_artifact_directory_and_ignored_when_blank() {
        let args = |path: &str, summary: &str| json!({"Path": path, "ArtifactMetadata": {"Summary": summary}});
        let root = Path::new("/data/artifacts");
        assert_eq!(
            Artifact::of(&args("/tmp/a.md", "s"), root).err().as_deref(),
            Some(
                "ArtifactMetadata was provided but /tmp/a.md is not a valid artifact path; artifacts must be in /data/artifacts/"
            )
        );
        assert!(matches!(
            Artifact::of(&args("/tmp/a.md", " "), root),
            Ok(None)
        ));
        assert!(matches!(
            Artifact::of(&args("/data/artifacts/a.md", "s"), root),
            Ok(Some(_))
        ));
    }
}
