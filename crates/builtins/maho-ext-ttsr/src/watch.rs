use crate::{
    coordinator::resolve_detection,
    detectors::{
        collapse::{COLLAPSE_DETECTOR, CollapseState, create_collapse_state},
        control_leak::{
            ControlLeakDetector, ControlLeakState, corroborates_control_leak,
            create_control_leak_detector,
        },
    },
    manager::{SourceMap, TtsrManager},
    prompts::{COLLAPSE_RULE_NAME, CONTROL_LEAK_RULE_NAME},
    types::*,
};
use std::collections::BTreeSet;
struct StreamTrack {
    collapse: CollapseState,
    leak: ControlLeakState,
}
pub struct WatchOutcome {
    pub resolution: Option<DetectionResolution>,
    pub rule_matches: Vec<TtsrRule>,
}
pub struct StreamWatcher {
    pub manager: TtsrManager,
    leak_detector: ControlLeakDetector,
    disabled_builtin: BTreeSet<String>,
    tracks: SourceMap<StreamTrack>,
    utf16_scratch: Vec<u16>,
}
impl StreamWatcher {
    pub fn new(manager: TtsrManager, disabled_builtin_rules: &[String]) -> Self {
        Self {
            manager,
            leak_detector: create_control_leak_detector(),
            disabled_builtin: disabled_builtin_rules.iter().cloned().collect(),
            tracks: SourceMap::default(),
            utf16_scratch: Vec::new(),
        }
    }
    pub fn reset(&mut self) {
        self.tracks.clear();
        self.manager.reset_buffers();
    }
    pub fn handle_delta(
        &mut self,
        source: TtsrStreamSource,
        stream_key: &str,
        delta: &str,
        generation: u64,
        tool_name: Option<&str>,
    ) -> WatchOutcome {
        let run_leak = !self.disabled_builtin.contains(CONTROL_LEAK_RULE_NAME);
        let run_collapse = !self.disabled_builtin.contains(COLLAPSE_RULE_NAME);
        let resolution = if run_leak || run_collapse {
            if !self.tracks.contains_key(source, stream_key) {
                self.tracks.insert(
                    source,
                    stream_key.to_owned(),
                    StreamTrack {
                        collapse: create_collapse_state(),
                        leak: self.leak_detector.create_state(),
                    },
                );
            }
            self.utf16_scratch.clear();
            if delta.is_ascii() {
                self.utf16_scratch.extend(delta.bytes().map(u16::from));
            } else {
                self.utf16_scratch.extend(delta.encode_utf16());
            }
            let context = DetectorContext {
                source,
                stream_key: stream_key.into(),
                generation,
            };
            if let Some(track) = self.tracks.get_mut(source, stream_key) {
                let leak = if run_leak {
                    self.leak_detector
                        .check_delta(&mut track.leak, &self.utf16_scratch, &context)
                } else {
                    None
                };
                let collapse = if run_collapse {
                    COLLAPSE_DETECTOR.check_delta(
                        &mut track.collapse,
                        &self.utf16_scratch,
                        &context,
                    )
                } else {
                    None
                };
                let corroborated = collapse.as_ref().filter(|matched| {
                    track
                        .leak
                        .pending_evidence
                        .as_ref()
                        .is_some_and(|evidence| {
                            corroborates_control_leak(
                                evidence,
                                matched.anomaly_start_offset,
                                track.leak.current_offset,
                            )
                        })
                });
                resolve_detection(leak.as_ref(), collapse.as_ref(), corroborated)
            } else {
                None
            }
        } else {
            None
        };
        let delta_utf16 = (run_leak || run_collapse).then_some(self.utf16_scratch.as_slice());
        let rule_matches = self.manager.check_delta_with_units(
            delta,
            delta_utf16,
            source,
            stream_key,
            tool_name,
            None,
        );
        WatchOutcome {
            resolution,
            rule_matches,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn leak_and_collapse_tracks_are_isolated() {
        let mut watcher = StreamWatcher::new(TtsrManager::new(Default::default()), &[]);
        watcher.handle_delta(TtsrStreamSource::Text, "a", "<bos> <bos>", 1, None);
        let quiet = watcher.handle_delta(TtsrStreamSource::Text, "b", "<bos>", 1, None);
        let loud = watcher.handle_delta(TtsrStreamSource::Text, "a", " <bos>", 1, None);
        assert!(quiet.resolution.is_none());
        assert_eq!(
            loud.resolution.unwrap().owner,
            DetectionOwner::ControlTokenLeak
        );
    }
    #[test]
    fn disabled_detectors_do_not_fire() {
        let mut watcher = StreamWatcher::new(
            TtsrManager::new(Default::default()),
            &[COLLAPSE_RULE_NAME.into(), CONTROL_LEAK_RULE_NAME.into()],
        );
        let result = watcher.handle_delta(
            TtsrStreamSource::Text,
            "a",
            &format!("<bos> <bos> <bos>{}", "!".repeat(300)),
            1,
            None,
        );
        assert!(result.resolution.is_none());
    }
    #[test]
    fn reset_clears_latched_detection() {
        let mut watcher = StreamWatcher::new(TtsrManager::new(Default::default()), &[]);
        let first = watcher.handle_delta(TtsrStreamSource::Text, "a", "<bos> <bos> <bos>", 1, None);
        assert!(first.resolution.is_some());
        watcher.reset();
        let result = watcher.handle_delta(TtsrStreamSource::Text, "a", "normal", 2, None);
        assert!(result.resolution.is_none());
    }
    #[test]
    fn adjacent_collapse_corroborates_control_leak() {
        let mut watcher = StreamWatcher::new(TtsrManager::new(Default::default()), &[]);
        let result = watcher.handle_delta(
            TtsrStreamSource::Text,
            "a",
            &format!("<|close|>{}", "!".repeat(300)),
            1,
            None,
        );
        assert_eq!(
            result.resolution.unwrap().owner,
            DetectionOwner::ControlTokenLeak
        );
    }
    fn feed_tool(watcher: &mut StreamWatcher, stream_key: &str, text: &str) -> bool {
        let mut fired = false;
        for chunk in text.as_bytes().chunks(7) {
            let delta = std::str::from_utf8(chunk).unwrap();
            if watcher
                .handle_delta(
                    TtsrStreamSource::Tool,
                    stream_key,
                    delta,
                    1,
                    Some("show_html_page"),
                )
                .resolution
                .is_some()
            {
                fired = true;
            }
        }
        fired
    }
    #[test]
    fn tool_arguments_never_latch_the_leak_detector() {
        let mut watcher = StreamWatcher::new(TtsrManager::new(Default::default()), &[]);
        assert!(!feed_tool(
            &mut watcher,
            "show_html_page:1",
            "{\"title\":\"t\",\"html\":\"<!doctype html><body><div><div><div><div>x</div></div></div></div></body>\"}"
        ));
        assert!(!feed_tool(
            &mut watcher,
            "show_html_page:2",
            "{\"html\":\"<s><s><s><s>old</s></s></s></s>\"}"
        ));
    }
    #[test]
    fn tool_arguments_still_latch_chat_template_controls() {
        let mut watcher = StreamWatcher::new(TtsrManager::new(Default::default()), &[]);
        assert!(feed_tool(
            &mut watcher,
            "write:1",
            &format!(
                "{{\"path\":\"a.txt\",\"content\":\"done {}\"}}",
                "<|im_end|>".repeat(6)
            )
        ));
    }
}
