//! `read_file` for images, documents, spreadsheets, audio and video. agy hands Gemini the file and
//! lets the service cut it; here the same window is cut with the system's converters and sent as
//! images, text and audio.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use maho_ai::{types::ImageContent, utils::abort::AbortSignal};
use maho_ext_api::{ContentBlock, ExtensionContext};
use serde::Deserialize;
use tokio::process::Command;

use crate::{
    spreadsheet::{self, SpreadsheetOptions},
    transcript::transcribe,
};

const PAGE_WINDOW: usize = 10;
const MAX_PAGES: usize = 100;
const FRAME_WINDOW: f64 = 60.0;
const MAX_FRAMES: f64 = 600.0;
const AUDIO_WINDOW: u64 = 300_000;
const MAX_AUDIO: u64 = 1_800_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Document,
    Spreadsheet,
    Audio,
    Video,
}

impl Kind {
    fn option(self) -> &'static str {
        match self {
            Self::Image => "ImageOptions",
            Self::Document => "DocumentOptions",
            Self::Spreadsheet => "SpreadsheetOptions",
            Self::Audio => "AudioOptions",
            Self::Video => "VideoOptions",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Options {
    image_options: Option<ImageOptions>,
    document_options: Option<DocumentOptions>,
    spreadsheet_options: Option<SpreadsheetOptions>,
    audio_options: Option<AudioOptions>,
    video_options: Option<VideoOptions>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ImageOptions {
    media_resolution: Option<Resolution>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DocumentOptions {
    start_page: Option<usize>,
    end_page: Option<usize>,
    media_resolution: Option<Resolution>,
    content_layers: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AudioOptions {
    start_time: Option<u64>,
    end_time: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VideoOptions {
    start_time: Option<u64>,
    end_time: Option<u64>,
    #[serde(rename = "FPS")]
    fps: Option<f64>,
    media_resolution: Option<Resolution>,
    content_layers: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resolution {
    Low,
    Medium,
    High,
}

impl Resolution {
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// The longest side, in pixels, a page or frame is drawn at.
    fn pixels(self) -> u32 {
        match self {
            Self::Low => 512,
            Self::Medium => 1024,
            Self::High => 2048,
        }
    }
}

impl Options {
    fn given(&self) -> impl Iterator<Item = Kind> {
        [
            self.document_options.as_ref().map(|_| Kind::Document),
            self.spreadsheet_options.as_ref().map(|_| Kind::Spreadsheet),
            self.video_options.as_ref().map(|_| Kind::Video),
            self.audio_options.as_ref().map(|_| Kind::Audio),
            self.image_options.as_ref().map(|_| Kind::Image),
        ]
        .into_iter()
        .flatten()
    }

    /// Refuses options meant for another kind of file.
    pub fn check(&self, path: &str, media: Option<(Kind, &str)>) -> Result<(), String> {
        let Some(wrong) = self
            .given()
            .find(|given| media.is_none_or(|(kind, _)| kind != *given))
        else {
            return Ok(());
        };
        let what = match wrong {
            Kind::Image => "binary image",
            Kind::Document => "binary document",
            Kind::Spreadsheet => "binary spreadsheet",
            Kind::Audio => "binary audio",
            Kind::Video => "binary video",
        };
        let is = media.map_or("text/plain", |(_, mime)| mime);
        Err(format!(
            "{} is only valid for {what} files, but {path:?} is {is}",
            wrong.option()
        ))
    }
}

/// What kind of media `path` is, from its first bytes and, where those are shared, its name.
pub fn detect(path: &str, head: &[u8]) -> Option<(Kind, &'static str)> {
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let at = |offset: usize, magic: &[u8]| head.get(offset..).is_some_and(|b| b.starts_with(magic));
    if at(0, b"\x89PNG") {
        return Some((Kind::Image, "image/png"));
    }
    if at(0, b"\xff\xd8\xff") {
        return Some((Kind::Image, "image/jpeg"));
    }
    if at(0, b"RIFF") && at(8, b"WEBP") {
        return Some((Kind::Image, "image/webp"));
    }
    if at(0, b"%PDF") {
        return Some((Kind::Document, "application/pdf"));
    }
    if at(0, b"RIFF") && at(8, b"WAVE") {
        return Some((Kind::Audio, "audio/wav"));
    }
    if at(4, b"ftyphei") || at(4, b"ftypmif1") {
        return Some(match extension.as_str() {
            "heif" => (Kind::Image, "image/heif"),
            _ => (Kind::Image, "image/heic"),
        });
    }
    let zip = at(0, b"PK\x03\x04");
    let ole = at(0, b"\xd0\xcf\x11\xe0");
    let found = match extension.as_str() {
        "docx" if zip => (
            Kind::Document,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        "pptx" if zip => (
            Kind::Document,
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ),
        "odt" if zip => (Kind::Document, "application/vnd.oasis.opendocument.text"),
        "odp" if zip => (
            Kind::Document,
            "application/vnd.oasis.opendocument.presentation",
        ),
        "doc" if ole => (Kind::Document, "application/msword"),
        "ppt" if ole => (Kind::Document, "application/vnd.ms-powerpoint"),
        "xlsx" if zip => (
            Kind::Spreadsheet,
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        "ods" if zip => (
            Kind::Spreadsheet,
            "application/vnd.oasis.opendocument.spreadsheet",
        ),
        "xls" if ole => (Kind::Spreadsheet, "application/vnd.ms-excel"),
        "mp3" => (Kind::Audio, "audio/mpeg"),
        "m4a" if at(4, b"ftyp") => (Kind::Audio, "audio/mp4"),
        "aac" => (Kind::Audio, "audio/aac"),
        "ogg" if at(0, b"OggS") => (Kind::Audio, "audio/ogg"),
        "opus" if at(0, b"OggS") => (Kind::Audio, "audio/opus"),
        "flac" if at(0, b"fLaC") => (Kind::Audio, "audio/flac"),
        "mp4" if at(4, b"ftyp") => (Kind::Video, "video/mp4"),
        "webm" if at(0, b"\x1a\x45\xdf\xa3") => (Kind::Video, "video/webm"),
        _ => return None,
    };
    Some(found)
}

/// A scratch directory removed with everything a converter left in it.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("mhc-agy-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)
            .map_err(|error| format!("cannot create a scratch directory: {error}"))?;
        Ok(Self(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The files named `prefix`…, in page or frame order.
    fn files(&self, prefix: &str) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.0)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(prefix))
            })
            .collect();
        files.sort();
        files
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs a converter to its end; it dies with the read when that is cancelled.
pub async fn convert(
    program: &str,
    args: &[&std::ffi::OsStr],
    signal: Option<&AbortSignal>,
) -> Result<Vec<u8>, String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let cancelled = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let output = tokio::select! {
        output = output => output,
        () = cancelled => return Err("Step was canceled".into()),
    };
    let output = output.map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => {
            format!("reading this file type needs {program:?}, which is not installed")
        }
        _ => format!("{program}: {error}"),
    })?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "{program} could not read the file: {}",
        detail.trim().lines().last().unwrap_or("unknown error")
    ))
}

pub async fn to_pdf(
    path: &Path,
    scratch: &Scratch,
    signal: Option<&AbortSignal>,
) -> Result<PathBuf, String> {
    office(path, "pdf", scratch, signal).await
}

/// `path` converted by LibreOffice, with a profile of its own so a running one is not in the way.
pub async fn office(
    path: &Path,
    format: &str,
    scratch: &Scratch,
    signal: Option<&AbortSignal>,
) -> Result<PathBuf, String> {
    let profile = format!(
        "-env:UserInstallation={}",
        crate::tasks::file_uri(&scratch.path().join("profile"))
    );
    convert(
        "soffice",
        &[
            profile.as_ref(),
            "--headless".as_ref(),
            "--convert-to".as_ref(),
            format.as_ref(),
            "--outdir".as_ref(),
            scratch.path().as_ref(),
            path.as_ref(),
        ],
        signal,
    )
    .await?;
    let name = path.file_stem().unwrap_or_default();
    let converted = scratch.path().join(name).with_extension(format);
    if converted.is_file() {
        Ok(converted)
    } else {
        Err("soffice could not read the file".into())
    }
}

fn block(path: &Path, mime: &str) -> Result<ContentBlock, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("failed to read file: {error}"))?;
    Ok(ContentBlock::Image(ImageContent {
        data: STANDARD.encode(bytes),
        mime_type: mime.into(),
    }))
}

/// Pages `from`-`to` of a PDF as the model sees them.
pub async fn pages(
    pdf: &Path,
    (from, to): (usize, usize),
    resolution: Resolution,
    scratch: &Scratch,
    signal: Option<&AbortSignal>,
) -> Result<Vec<ContentBlock>, String> {
    let (from, to) = (from.to_string(), to.to_string());
    let pixels = resolution.pixels().to_string();
    let drawn = convert(
        "pdftoppm",
        &[
            "-jpeg".as_ref(),
            "-f".as_ref(),
            from.as_ref(),
            "-l".as_ref(),
            to.as_ref(),
            "-scale-to".as_ref(),
            pixels.as_ref(),
            pdf.as_ref(),
            scratch.path().join("page").as_ref(),
        ],
        signal,
    )
    .await;
    match drawn {
        // Pages past the end show nothing, as in agy.
        Err(error) if error.contains("Wrong page range") => Ok(Vec::new()),
        Err(error) => Err(error),
        Ok(_) => scratch
            .files("page")
            .iter()
            .map(|path| block(path, "image/jpeg"))
            .collect(),
    }
}

/// The first and last of the window `start`..`end` names, and whether it is the default one.
fn page_window(options: &DocumentOptions) -> Result<(usize, usize, bool), String> {
    for (name, page) in [
        ("StartPage", options.start_page),
        ("EndPage", options.end_page),
    ] {
        if page == Some(0) {
            return Err(format!("DocumentOptions.{name} (0) must be at least 1"));
        }
    }
    Ok(match (options.start_page, options.end_page) {
        (Some(start), Some(end)) if start > end => {
            return Err(format!(
                "DocumentOptions.StartPage ({start}) must be less than or equal to DocumentOptions.EndPage ({end})"
            ));
        }
        (Some(start), Some(end)) => (start, end.min(start + MAX_PAGES - 1), false),
        (Some(start), None) => (start, start + PAGE_WINDOW - 1, true),
        (None, Some(end)) => ((end + 1).saturating_sub(PAGE_WINDOW).max(1), end, true),
        (None, None) => (1, PAGE_WINDOW, true),
    })
}

pub fn shown(mime: &str, details: &[String]) -> String {
    if details.is_empty() {
        format!("Showing binary file of type {mime}")
    } else {
        format!(
            "Showing binary file of type {mime} ({})",
            details.join(", ")
        )
    }
}

/// Reads `path` as `kind`; an image comes from mhc's own reader and is only labelled here.
pub async fn read(
    path: &Path,
    (kind, mime): (Kind, &str),
    options: Options,
    ctx: &ExtensionContext,
    signal: Option<&AbortSignal>,
) -> Result<Vec<ContentBlock>, String> {
    match kind {
        Kind::Image => {
            let details = options
                .image_options
                .and_then(|options| options.media_resolution)
                .map(|level| format!("MediaResolution={}", level.name()));
            Ok(vec![ContentBlock::text(shown(
                mime,
                &details.into_iter().collect::<Vec<_>>(),
            ))])
        }
        Kind::Document => {
            document(
                path,
                mime,
                options.document_options.unwrap_or_default(),
                signal,
            )
            .await
        }
        Kind::Spreadsheet => {
            spreadsheet::read(
                path,
                mime,
                options.spreadsheet_options.unwrap_or_default(),
                signal,
            )
            .await
        }
        Kind::Audio => {
            audio(
                path,
                mime,
                options.audio_options.unwrap_or_default(),
                signal,
            )
            .await
        }
        Kind::Video => {
            video(
                path,
                mime,
                options.video_options.unwrap_or_default(),
                ctx,
                signal,
            )
            .await
        }
    }
}

async fn document(
    path: &Path,
    mime: &str,
    options: DocumentOptions,
    signal: Option<&AbortSignal>,
) -> Result<Vec<ContentBlock>, String> {
    let (from, to, default) = page_window(&options)?;
    let resolution = options.media_resolution.unwrap_or(Resolution::Medium);
    let layers = options
        .content_layers
        .filter(|layers| !layers.is_empty())
        .unwrap_or_else(|| vec!["page_image".into()]);
    let range = if from == to {
        format!("page {from}")
    } else {
        format!("pages {from}–{to}")
    };
    let header = match options.end_page {
        Some(end) if end > to => format!(
            "Requested pages {from}–{end}; showing {from}–{to} (max per view). Continue from page {}.",
            to + 1
        ),
        _ if default => {
            format!("Showing {range} (default window). Set StartPage/EndPage to view other pages.")
        }
        _ => format!("Showing {range}."),
    };
    let mut content = vec![ContentBlock::text(format!(
        "{header}\n{}",
        shown(
            mime,
            &[
                format!("StartPage={from}"),
                format!("EndPage={to}"),
                format!("MediaResolution={}", resolution.name()),
                format!("ContentLayers=[{}]", layers.join(",")),
            ]
        )
    ))];
    let scratch = Scratch::new()?;
    let pdf = if mime == "application/pdf" {
        path.to_path_buf()
    } else {
        to_pdf(path, &scratch, signal).await?
    };
    if layers.iter().any(|layer| layer == "page_text") {
        let (first, last) = (from.to_string(), to.to_string());
        let text = convert(
            "pdftotext",
            &[
                "-layout".as_ref(),
                "-f".as_ref(),
                first.as_ref(),
                "-l".as_ref(),
                last.as_ref(),
                pdf.as_ref(),
                "-".as_ref(),
            ],
            signal,
        )
        .await;
        let text = match text {
            Err(error) if error.contains("Wrong page range") => String::new(),
            other => String::from_utf8_lossy(&other?).into_owned(),
        };
        for (index, page) in text.split_terminator('\x0c').enumerate() {
            content.push(ContentBlock::text(format!(
                "Page {}:\n{}",
                from + index,
                page.trim_end()
            )));
        }
    }
    if layers.iter().any(|layer| layer == "page_image") {
        content.extend(pages(&pdf, (from, to), resolution, &scratch, signal).await?);
    }
    Ok(content)
}

/// What ffprobe prints for one entry of an audio or video file.
async fn probe(path: &Path, entry: &str, signal: Option<&AbortSignal>) -> Result<String, String> {
    let text = convert(
        "ffprobe",
        &[
            "-v".as_ref(),
            "error".as_ref(),
            "-show_entries".as_ref(),
            entry.as_ref(),
            "-of".as_ref(),
            "csv=p=0".as_ref(),
            path.as_ref(),
        ],
        signal,
    )
    .await?;
    Ok(String::from_utf8_lossy(&text).trim().to_owned())
}

/// The length of an audio or video file in milliseconds.
async fn duration(path: &Path, signal: Option<&AbortSignal>) -> Result<u64, String> {
    let seconds: f64 = probe(path, "format=duration", signal)
        .await?
        .parse()
        .map_err(|_| "the file has no duration".to_owned())?;
    Ok((seconds * 1000.0).round() as u64)
}

/// The window a time range names within `total`, and whether it is a default one.
fn time_window(
    option: &str,
    (start, end): (Option<u64>, Option<u64>),
    (window, longest): (u64, u64),
    total: u64,
) -> Result<(u64, u64, bool), String> {
    if let (Some(start), Some(end)) = (start, end)
        && start >= end
    {
        return Err(format!(
            "{option}.StartTime ({start} ms) must be strictly less than {option}.EndTime ({end} ms)"
        ));
    }
    let (from, to, default) = match (start, end) {
        (Some(start), Some(end)) => (start, end.min(start + longest), false),
        (Some(start), None) => (start, start + window, true),
        (None, Some(end)) => (end.saturating_sub(window), end, true),
        (None, None) => (0, window, true),
    };
    if from >= total {
        return Err(format!(
            "model output error: invalid tool call error (invalid_args) resolving the {option} time range: start ({from}) is past the end ({total})"
        ));
    }
    Ok((from, to.min(total), default))
}

/// `asked` is the end the call named.
fn time_header(from: u64, to: u64, asked: Option<u64>, total: u64, default: bool) -> String {
    if let Some(end) = asked.map(|end| end.min(total)).filter(|end| *end > to) {
        return format!(
            "Requested {from}–{end} ms; showing {from}–{to} ms of {total} ms (max per view). Continue from {to} ms."
        );
    }
    let hint = if default {
        " (default window). Set StartTime/EndTime to view other ranges."
    } else {
        "."
    };
    format!("Showing {from}–{to} ms of {total} ms{hint}")
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

async fn clip_audio(
    path: &Path,
    (from, to): (u64, u64),
    scratch: &Scratch,
    signal: Option<&AbortSignal>,
) -> Result<ContentBlock, String> {
    let clip = scratch.path().join("clip.mp3");
    let (start, length) = (seconds(from), seconds(to - from));
    convert(
        "ffmpeg",
        &[
            "-v".as_ref(),
            "error".as_ref(),
            "-ss".as_ref(),
            start.as_ref(),
            "-t".as_ref(),
            length.as_ref(),
            "-i".as_ref(),
            path.as_ref(),
            "-vn".as_ref(),
            "-b:a".as_ref(),
            "64k".as_ref(),
            clip.as_ref(),
        ],
        signal,
    )
    .await?;
    block(&clip, "audio/mpeg")
}

async fn audio(
    path: &Path,
    mime: &str,
    options: AudioOptions,
    signal: Option<&AbortSignal>,
) -> Result<Vec<ContentBlock>, String> {
    let range = (options.start_time, options.end_time);
    // A reversed range is refused before the file is probed.
    time_window("AudioOptions", range, (AUDIO_WINDOW, MAX_AUDIO), u64::MAX)?;
    let total = duration(path, signal).await?;
    let (from, to, default) = time_window("AudioOptions", range, (AUDIO_WINDOW, MAX_AUDIO), total)?;
    let mut details = Vec::new();
    if from > 0 {
        details.push(format!("StartTime={from}"));
    }
    details.push(format!("EndTime={to}"));
    let scratch = Scratch::new()?;
    Ok(vec![
        ContentBlock::text(format!(
            "{}\n{}",
            time_header(from, to, range.1, total, default),
            shown(mime, &details)
        )),
        clip_audio(path, (from, to), &scratch, signal).await?,
    ])
}

async fn video(
    path: &Path,
    mime: &str,
    options: VideoOptions,
    ctx: &ExtensionContext,
    signal: Option<&AbortSignal>,
) -> Result<Vec<ContentBlock>, String> {
    let fps = options.fps.unwrap_or(1.0);
    if !(fps > 0.0 && fps <= 24.0) {
        return Err(format!("VideoOptions.FPS ({fps}) must be in (0, 24]"));
    }
    let resolution = options.media_resolution.unwrap_or(Resolution::Low);
    let layers = options
        .content_layers
        .filter(|layers| !layers.is_empty())
        .unwrap_or_else(|| vec!["frames".into(), "audio".into()]);
    let has = |name: &str| layers.iter().any(|layer| layer == name);
    let lasting = |frames: f64| (frames / fps * 1000.0).round() as u64;
    let range = (options.start_time, options.end_time);
    let window = if has("frames") {
        (lasting(FRAME_WINDOW), lasting(MAX_FRAMES))
    } else {
        (AUDIO_WINDOW, MAX_AUDIO)
    };
    time_window("VideoOptions", range, window, u64::MAX)?;
    let total = duration(path, signal).await?;
    let (from, to, default) = time_window("VideoOptions", range, window, total)?;
    let mut details = Vec::new();
    if from > 0 {
        details.push(format!("StartTime={from}"));
    }
    details.push(format!("EndTime={to}"));
    if let Some(fps) = options.fps {
        details.push(format!("FPS={fps}"));
    }
    details.extend([
        format!("MediaResolution={}", resolution.name()),
        format!("ContentLayers=[{}]", layers.join(",")),
    ]);
    let mut content = vec![ContentBlock::text(format!(
        "{}\n{}",
        time_header(from, to, range.1, total, default),
        shown(mime, &details)
    ))];
    let scratch = Scratch::new()?;
    if has("frames") {
        let (start, length) = (seconds(from), seconds(to - from));
        let side = resolution.pixels();
        let filter = format!(
            "fps={fps},scale=w='min({side},iw)':h='min({side},ih)':force_original_aspect_ratio=decrease"
        );
        convert(
            "ffmpeg",
            &[
                "-v".as_ref(),
                "error".as_ref(),
                "-ss".as_ref(),
                start.as_ref(),
                "-t".as_ref(),
                length.as_ref(),
                "-i".as_ref(),
                path.as_ref(),
                "-an".as_ref(),
                "-vf".as_ref(),
                filter.as_ref(),
                scratch.path().join("frame%05d.jpg").as_ref(),
            ],
            signal,
        )
        .await?;
        for (index, frame) in scratch.files("frame").iter().enumerate() {
            let at = from + (index as f64 / fps * 1000.0).round() as u64;
            content.push(ContentBlock::text(format!("[{at} ms]")));
            content.push(block(frame, "image/jpeg")?);
        }
    }
    if (has("audio") || has("transcript"))
        && probe(path, "stream=codec_type", signal)
            .await?
            .lines()
            .any(|kind| kind.trim_end_matches(',') == "audio")
    {
        let track = clip_audio(path, (from, to), &scratch, signal).await?;
        if has("transcript") {
            let text = transcribe(ctx, track.clone(), from, signal).await?;
            if !text.is_empty() {
                content.push(ContentBlock::text(text));
            }
        }
        if has("audio") {
            content.push(track);
        }
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(start: Option<usize>, end: Option<usize>) -> Result<(usize, usize, bool), String> {
        page_window(&DocumentOptions {
            start_page: start,
            end_page: end,
            ..DocumentOptions::default()
        })
    }

    #[test]
    fn page_windows_follow_agy() {
        assert_eq!(window(None, None), Ok((1, 10, true)));
        assert_eq!(window(Some(11), None), Ok((11, 20, true)));
        assert_eq!(window(None, Some(25)), Ok((16, 25, true)));
        assert_eq!(window(None, Some(4)), Ok((1, 4, true)));
        assert_eq!(window(Some(1), Some(500)), Ok((1, 100, false)));
        assert_eq!(
            window(Some(5), Some(2)),
            Err("DocumentOptions.StartPage (5) must be less than or equal to DocumentOptions.EndPage (2)".into())
        );
    }

    #[test]
    fn time_windows_follow_agy() {
        let of = |start, end| {
            time_window(
                "AudioOptions",
                (start, end),
                (AUDIO_WINDOW, MAX_AUDIO),
                3000,
            )
            .map(|(from, to, default)| time_header(from, to, end, 3000, default))
        };
        assert_eq!(
            of(None, None).as_deref(),
            Ok(
                "Showing 0–3000 ms of 3000 ms (default window). Set StartTime/EndTime to view other ranges."
            )
        );
        assert_eq!(
            of(Some(1000), Some(2000)).as_deref(),
            Ok("Showing 1000–2000 ms of 3000 ms.")
        );
        assert_eq!(
            of(Some(9000), None),
            Err("model output error: invalid tool call error (invalid_args) resolving the AudioOptions time range: start (9000) is past the end (3000)".into())
        );
        assert_eq!(
            of(Some(2000), Some(1000)),
            Err("AudioOptions.StartTime (2000 ms) must be strictly less than AudioOptions.EndTime (1000 ms)".into())
        );
    }

    #[test]
    fn a_range_past_the_limit_says_where_to_go_on() {
        assert_eq!(
            time_header(0, 1_800_000, Some(5_000_000), 4_000_000, false),
            "Requested 0–4000000 ms; showing 0–1800000 ms of 4000000 ms (max per view). Continue from 1800000 ms."
        );
        assert_eq!(
            time_header(3_900_000, 4_000_000, Some(5_000_000), 4_000_000, false),
            "Showing 3900000–4000000 ms of 4000000 ms."
        );
    }

    #[test]
    fn options_for_another_kind_are_refused() {
        let options: Options =
            serde_json::from_value(serde_json::json!({"ImageOptions": {"MediaResolution": "low"}}))
                .expect("options");
        assert_eq!(
            options.check("/d/doc.pdf", Some((Kind::Document, "application/pdf"))),
            Err("ImageOptions is only valid for binary image files, but \"/d/doc.pdf\" is application/pdf".into())
        );
        assert_eq!(
            options.check("/d/a.png", Some((Kind::Image, "image/png"))),
            Ok(())
        );
    }
}
