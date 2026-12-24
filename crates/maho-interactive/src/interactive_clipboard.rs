//! What a paste brings into the editor. The clipboard itself is `maho_core::utils::clipboard`.

use maho_core::utils::clipboard::{read_clipboard_file_paths, read_clipboard_text_with};
use maho_core::utils::clipboard_command::{ClipboardIo, clipboard_env};
use maho_core::utils::clipboard_image::read_clipboard_image_with;
use std::path::{Path, PathBuf};

/// The content a clipboard paste found.
pub enum Pasted {
    /// Copied files; `image` holds the content when they are one image file.
    Files {
        paths: Vec<String>,
        image: Option<maho_ai::types::ImageContent>,
    },
    Image(maho_ai::types::ImageContent),
    Text(Option<String>),
}

/// The reading half of senpi's `handleClipboardPaste`: copied files, else a bitmap, else text.
/// `text_only` skips the first two.
pub async fn read_paste(
    io: &dyn ClipboardIo,
    text_only: bool,
    auto_resize: bool,
) -> Result<Pasted, String> {
    let env = clipboard_env();
    let platform = maho_tui::native_platform::node_platform();
    let mut image_error = None;
    if !text_only {
        // Files come first: with them a file manager also copies their names and icons.
        if let Some(paths) = read_clipboard_file_paths(io)? {
            let image = match paths.as_slice() {
                [path] if is_image_file(Path::new(path)) => {
                    read_image_file(Path::new(path), auto_resize).await
                }
                _ => None,
            };
            return Ok(Pasted::Files { paths, image });
        }
        match read_clipboard_image_with(&env, platform, io).await {
            Ok(Some(image)) => {
                if let Some(image) =
                    process_image(&image.bytes, &image.mime_type, auto_resize).await
                {
                    return Ok(Pasted::Image(image));
                }
            }
            Ok(None) => {}
            Err(error) => image_error = Some(error),
        }
    }
    let text = read_clipboard_text_with(&env, platform, io).await;
    match image_error {
        // An unreadable image must not hide the text copied along with it.
        Some(error) if text.is_none() => Err(error),
        _ => Ok(Pasted::Text(text)),
    }
}

/// senpi `processImage`: convert an unsupported format to PNG, then (unless disabled) resize it
/// under the inline image limits. `None` when the bytes cannot be decoded.
pub async fn process_image(
    bytes: &[u8],
    mime_type: &str,
    auto_resize: bool,
) -> Option<maho_ai::types::ImageContent> {
    let options = maho_core::utils::image_process::ProcessImageOptions {
        auto_resize_images: Some(auto_resize),
        ..Default::default()
    };
    let processed = maho_core::utils::image_process::process_image(bytes, mime_type, options)
        .await
        .ok()?;
    Some(maho_ai::types::ImageContent {
        data: processed.data,
        mime_type: processed.mime_type,
    })
}

/// The largest image file a pasted path may attach; matches the clipboard read bound.
const MAX_PASTED_IMAGE_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// The image file a paste names, when the whole paste is one path to an existing image file.
///
/// Terminals that cannot forward a bitmap (Ferryx remote panes, drag-and-drop) save the image and
/// paste its path, optionally shell-quoted and followed by a space. Such a paste is attached as an
/// image instead of inserted as text.
pub fn pasted_image_path(pasted: &str) -> Option<PathBuf> {
    let trimmed = pasted.trim();
    if trimmed.is_empty() || trimmed.contains(['\n', '\r']) {
        return None;
    }
    let unquoted = if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        inner.replace("'\\''", "'")
    } else if let Some(inner) = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        inner.to_owned()
    } else {
        unescape_shell(trimmed)
    };
    // A name can contain what looks like an escape, so the text itself is the second choice.
    let candidates = match unquoted.strip_prefix("file://") {
        Some(rest) => [
            maho_tools::path_utils::expand_path(&unquoted, Path::new("")),
            PathBuf::from(rest),
        ],
        None => [
            maho_tools::path_utils::expand_shell_path(&unquoted),
            maho_tools::path_utils::expand_shell_path(trimmed),
        ],
    };
    candidates.into_iter().find(|path| is_image_file(path))
}

/// A dropped path as the terminal escaped it for the shell. A Windows path keeps its separators.
fn unescape_shell(text: &str) -> String {
    if cfg!(windows) {
        return text.replace("\\ ", " ");
    }
    let mut unescaped = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        // A backslash at the end escapes nothing.
        let escaped = (character == '\\').then(|| characters.next()).flatten();
        unescaped.push(escaped.unwrap_or(character));
    }
    unescaped
}

/// Whether `path` names an existing image file of a size a paste may attach.
fn is_image_file(path: &Path) -> bool {
    let known_extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff"
            )
        });
    known_extension
        && path.is_absolute()
        && std::fs::metadata(path).is_ok_and(|metadata| {
            metadata.is_file()
                && metadata.len() > 0
                && metadata.len() <= MAX_PASTED_IMAGE_FILE_BYTES
        })
}

/// Read and process the image file [`pasted_image_path`] found. `None` when it does not decode.
pub async fn read_image_file(
    path: &Path,
    auto_resize: bool,
) -> Option<maho_ai::types::ImageContent> {
    let bytes = tokio::fs::read(path).await.ok()?;
    let mime_type = maho_tools::read::detect_supported_image_mime_type(&bytes)
        .unwrap_or("application/octet-stream");
    process_image(&bytes, mime_type, auto_resize).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1x1 RGBA PNG.
    const TINY_PNG: [u8; 70] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[tokio::test]
    async fn process_image_converts_an_unsupported_format_to_png() {
        let processed = process_image(&TINY_PNG, "image/bmp", false)
            .await
            .expect("decodes");
        assert_eq!(processed.mime_type, "image/png");
        assert!(
            process_image(b"not an image", "image/bmp", false)
                .await
                .is_none()
        );
    }

    #[test]
    fn pasted_image_path_accepts_only_one_existing_image_file() {
        let directory = tempfile::tempdir().expect("tempdir");
        let image = directory.path().join("shot one.png");
        std::fs::write(&image, TINY_PNG).expect("write image");
        let text = directory.path().join("notes.txt");
        std::fs::write(&text, b"text").expect("write text");
        let display = image.display().to_string();
        assert_eq!(
            pasted_image_path(&format!("'{display}' ")),
            Some(image.clone()),
            "a quoted path with the trailing space Ferryx adds"
        );
        assert_eq!(
            pasted_image_path(&format!("\"{display}\"")),
            Some(image.clone())
        );
        assert_eq!(
            pasted_image_path(&display.replace(' ', "\\ ")),
            Some(image.clone()),
            "a backslash-escaped path"
        );
        assert_eq!(pasted_image_path(&format!("file://{display}")), Some(image));
        assert_eq!(
            pasted_image_path(&text.display().to_string()),
            None,
            "not an image extension"
        );
        assert_eq!(
            pasted_image_path(&directory.path().join("missing.png").display().to_string()),
            None
        );
        assert_eq!(
            pasted_image_path(&format!("look at {display}")),
            None,
            "a sentence is text"
        );
        assert_eq!(
            pasted_image_path("shot.png"),
            None,
            "a relative path is text"
        );
        assert_eq!(pasted_image_path(""), None);
    }

    #[test]
    fn pasted_image_path_reads_file_urls() {
        let directory = tempfile::tempdir().expect("tempdir");
        for (name, encoded) in [
            ("a b.png", "a%20b.png"),
            (
                "Screenshot (1) & 2.png",
                "Screenshot%20%281%29%20%26%202.png",
            ),
            ("한글.png", "%ED%95%9C%EA%B8%80.png"),
        ] {
            let image = directory.path().join(name);
            std::fs::write(&image, TINY_PNG).expect("write image");
            let parent = directory.path().display().to_string().replace('\\', "/");
            let root = if parent.starts_with('/') { "" } else { "/" };
            let pasted = format!("file://{root}{parent}/{encoded}");
            assert_eq!(pasted_image_path(&pasted), Some(image), "{pasted}");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn pasted_image_path_undoes_shell_escapes() {
        let directory = tempfile::tempdir().expect("tempdir");
        for (name, escaped) in [
            ("Screenshot (1).png", "Screenshot\\ \\(1\\).png"),
            ("this & that.png", "this\\ \\&\\ that.png"),
            ("한글 스크린샷.png", "한글\\ 스크린샷.png"),
            ("back\\slash.png", "back\\\\slash.png"),
            // A terminal that pastes the name as it is.
            ("raw\\name.png", "raw\\name.png"),
        ] {
            let image = directory.path().join(name);
            std::fs::write(&image, TINY_PNG).expect("write image");
            let pasted = format!("{}/{escaped}", directory.path().display());
            assert_eq!(pasted_image_path(&pasted), Some(image), "{pasted}");
        }
        let image = directory.path().join("100%.png");
        std::fs::write(&image, TINY_PNG).expect("write image");
        assert_eq!(
            pasted_image_path(&format!("file://{}", image.display())),
            Some(image),
            "a file URL the terminal did not encode"
        );
    }
}
