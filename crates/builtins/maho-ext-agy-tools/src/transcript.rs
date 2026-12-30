//! The `transcript` layer of a video. agy's service writes it; here the session's model does, from
//! the audio track.

use maho_ai::{
    types::{Context, Message, SimpleStreamOptions, StopReason, UserContent, UserMessage},
    utils::abort::AbortSignal,
};
use maho_ext_api::{ContentBlock, ExtensionContext};

const REQUEST: &str = "Transcribe the speech in this audio verbatim, in its own language. Write one line per continuous stretch of speech as MM:SS, a space, then the words, where MM:SS is when the stretch starts. Keep a stretch on one line even when the speaker changes; begin a new line only after a clear pause. Output only those lines, and nothing at all when there is no speech.";

/// The speech in `track`, which starts `from` milliseconds into the file, as `MM:SS words` lines.
pub async fn transcribe(
    ctx: &ExtensionContext,
    track: ContentBlock,
    from: u64,
    signal: Option<&AbortSignal>,
) -> Result<String, String> {
    let model = ctx
        .model
        .clone()
        .ok_or("no model is selected to transcribe the audio")?;
    let auth = ctx
        .model_registry
        .get_api_key_and_headers(&model)
        .await
        .map_err(|error| error.message)?;
    let mut options = SimpleStreamOptions::default();
    options.stream.request.api_key = auth.auth.api_key;
    options.stream.request.headers = auth.auth.headers;
    options.stream.request.env = auth.env;
    options.stream.request.signal = signal.cloned();
    options.stream.extra_body = auth.extra_body;
    let context = Context {
        messages: vec![Message::User(UserMessage {
            details: None,
            content: UserContent::Blocks(vec![ContentBlock::text(REQUEST), track]),
            timestamp: jiff::Timestamp::now().as_millisecond(),
        })],
        ..Default::default()
    };
    let reply = ctx
        .model_registry
        .stream_simple(&model, &context, Some(options))
        .map_err(|error| error.message)?
        .result()
        .await
        .map_err(|error| error.to_string())?;
    if matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
        return Err(format!(
            "failed to transcribe the audio: {}",
            reply.error_message.unwrap_or_default()
        ));
    }
    let text: String = reply
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    Ok(shifted(text.trim(), from / 1000))
}

/// Moves the clip's times to the file's.
fn shifted(text: &str, by: u64) -> String {
    text.lines()
        .map(|line| {
            let moved = line.split_once(' ').and_then(|(time, words)| {
                let (minutes, seconds) = time.split_once(':')?;
                let at = minutes.parse::<u64>().ok()? * 60 + seconds.parse::<u64>().ok()? + by;
                Some(format!("{:02}:{:02} {words}", at / 60, at % 60))
            });
            moved.unwrap_or_else(|| line.to_owned())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_count_from_the_start_of_the_file() {
        assert_eq!(
            shifted("00:00 Hello there.\n00:59 Bye.", 61),
            "01:01 Hello there.\n02:00 Bye."
        );
    }
}
