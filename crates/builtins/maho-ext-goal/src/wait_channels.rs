//! Port of `goal/wait-channels.ts`: what a goal waits for. A wait may stay silent only while each of its channels can
//! still deliver, so this owner keeps what the model has to hear: a channel that stalled, one that has been silent for
//! long, and a count that fell without anything being delivered.
//!
//! ADAPTATION: live counts stay in `MonitorAwareGoalContinuation::wake_sources`, which other modules read. Upstream's
//! `expect` and `giveUpOnUnreported` serve a wait restored in a new host; mhc continues the goal there at once, so
//! nothing has to be waited for.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

struct Loss {
    from: f64,
    to: f64,
}
/// Each notice is told once, and again only after the channel was fine in between.
struct Notice {
    source: String,
    text: String,
    told: bool,
}
#[derive(Default)]
pub struct WaitChannels {
    stalled: BTreeMap<String, BTreeSet<String>>,
    /// Sources whose reports list the channels that can no longer deliver.
    reporting: BTreeSet<String>,
    /// Sources whose channels are child lanes that notify when they finish.
    children: BTreeSet<String>,
    losses: BTreeMap<String, Loss>,
    total_before_loss: f64,
    notices: BTreeMap<String, Notice>,
    /// Stalls a turn heard about before their report arrived here.
    told_early: BTreeSet<String>,
}
impl WaitChannels {
    /// Takes one report and returns how many of its `active` channels can still deliver. `live` holds the counts from
    /// before the report.
    pub fn report(
        &mut self,
        live: &BTreeMap<String, f64>,
        source: &str,
        active: f64,
        event: Option<&Value>,
    ) -> f64 {
        let list = |key: &str| {
            event
                .and_then(|event| event.get(key))
                .and_then(Value::as_array)
        };
        let mut notices = BTreeMap::new();
        let mut stalled = BTreeSet::new();
        for item in list("stalled").into_iter().flatten() {
            let (Some(id), Some(reason)) = (item["id"].as_str(), item["reason"].as_str()) else {
                continue;
            };
            stalled.insert(id.to_owned());
            notices.insert(
                stalled_key(source, id),
                format!("{} can no longer deliver: {reason}.", label(id, item)),
            );
        }
        for item in list("silent").into_iter().flatten() {
            let (Some(id), Some(since)) = (item["id"].as_str(), item["sinceMs"].as_i64()) else {
                continue;
            };
            let at = jiff::Timestamp::from_millisecond(since).unwrap_or(jiff::Timestamp::MIN);
            notices.insert(
                format!("silent:{source}:{id}:{since}"),
                format!(
                    "{} has produced nothing since {at:.3}. It may still be working: look at it.",
                    label(id, item)
                ),
            );
        }
        if list("stalled").is_some() {
            self.reporting.insert(source.to_owned());
        } else {
            self.reporting.remove(source);
        }
        let kind = event.and_then(|event| event.get("kind"));
        if kind.map_or(source == "senpi-task", |kind| kind == "children") {
            self.children.insert(source.to_owned());
        } else {
            self.children.remove(source);
        }
        self.notices
            .retain(|key, notice| notice.source != source || notices.contains_key(key));
        for (key, text) in notices {
            let told = self.told_early.remove(&key);
            self.notices
                .entry(key)
                .and_modify(|notice| notice.text.clone_from(&text))
                .or_insert(Notice {
                    source: source.to_owned(),
                    text,
                    told,
                });
        }
        let before = live.get(source).copied().unwrap_or(0.0);
        let total_before = live.values().sum::<f64>();
        let now = (active - stalled.len() as f64).max(0.0);
        let known = self.stalled.insert(source.to_owned(), stalled.clone());
        // One that stalled in between is not gone without a word: its own notice names it.
        let newly_stalled = stalled
            .iter()
            .filter(|id| known.as_ref().is_none_or(|known| !known.contains(*id)))
            .count() as f64;
        if total_before - before + now == 0.0 {
            // The wait is over, and what its last channels had to say may still be on the way.
            self.losses.clear();
        } else if now + newly_stalled < before {
            if self.losses.is_empty() {
                self.total_before_loss = total_before;
            }
            let from = self.losses.get(source).map_or(before, |loss| loss.from);
            self.losses
                .insert(source.to_owned(), Loss { from, to: now });
        } else if self.losses.get(source).is_some_and(|loss| now >= loss.from) {
            self.losses.remove(source);
        }
        now
    }
    /// A turn heard by itself that these channels stalled: their own notice was among its messages.
    pub fn note_told<'a>(&mut self, source: &str, ids: impl IntoIterator<Item = &'a str>) {
        for id in ids {
            let key = stalled_key(source, id);
            match self.notices.get_mut(&key) {
                Some(notice) => notice.told = true,
                None => {
                    self.told_early.insert(key);
                }
            }
        }
    }
    /// A count that fell is explained by the turn that ran since. Returns whether one had fallen.
    pub fn explain_losses(&mut self, live: &BTreeMap<String, f64>) -> bool {
        let lost = self.has_loss(live);
        self.losses.clear();
        lost
    }
    pub fn has_untold_notice(&self) -> bool {
        self.notices.values().any(|notice| !notice.told)
    }
    /// Something else may have taken a lost channel's place, such as the queue that holds its result.
    pub fn has_loss(&self, live: &BTreeMap<String, f64>) -> bool {
        !self.losses.is_empty() && live.values().sum::<f64>() < self.total_before_loss
    }
    /// What the next continuation has to say, each line once.
    pub fn take_notices(&mut self, live: &BTreeMap<String, f64>) -> Vec<String> {
        let mut texts = Vec::new();
        for notice in self.notices.values_mut().filter(|notice| !notice.told) {
            notice.told = true;
            texts.push(notice.text.clone());
        }
        if self.has_loss(live) {
            texts.extend(self.losses.iter().map(|(source, loss)| {
                format!(
                    "{source} went from {} to {} live channels and delivered nothing.",
                    loss.from, loss.to
                )
            }));
        }
        self.losses.clear();
        texts
    }
    pub fn children(&self, live: &BTreeMap<String, f64>) -> f64 {
        self.children
            .iter()
            .filter_map(|source| live.get(source))
            .sum()
    }
    pub fn reports_stalls(&self, source: &str) -> bool {
        self.reporting.contains(source)
    }
}
fn stalled_key(source: &str, id: &str) -> String {
    format!("stalled:{source}:{id}")
}
fn label(id: &str, item: &Value) -> String {
    item["description"].as_str().map_or_else(
        || id.to_owned(),
        |description| format!("{id} ({description})"),
    )
}
/// `pausedMonitorsToldIn`: the watches whose end or pause these messages tell the model about.
pub fn paused_monitors_told_in(messages: &[maho_agent::types::AgentMessage]) -> Vec<String> {
    use maho_agent::types::{AgentMessage, CustomAgentMessage};
    messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Custom(CustomAgentMessage::Custom(custom))
                if custom.custom_type == crate::continuation::MONITOR_NOTIFICATION_CUSTOM_TYPE =>
            {
                custom.details.as_ref()?.get("monitors")?.as_array()
            }
            _ => None,
        })
        .flatten()
        .filter(|monitor| {
            monitor["kinds"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "summary"))
        })
        .filter_map(|monitor| monitor["id"].as_str().map(str::to_owned))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn live(counts: &[(&str, f64)]) -> BTreeMap<String, f64> {
        counts
            .iter()
            .map(|(source, count)| ((*source).to_owned(), *count))
            .collect()
    }
    #[test]
    fn a_stalled_channel_is_not_live_and_is_told_once_until_it_recovers() {
        let mut channels = WaitChannels::default();
        let stalled = json!({"stalled":[{"id":"m1","description":"CI","reason":"it is paused"}]});
        let before = live(&[("terminal-monitors", 2.0)]);
        assert_eq!(
            channels.report(&before, "terminal-monitors", 2.0, Some(&stalled)),
            1.0
        );
        let now = live(&[("terminal-monitors", 1.0)]);
        assert_eq!(
            channels.take_notices(&now),
            ["m1 (CI) can no longer deliver: it is paused."]
        );
        channels.report(&now, "terminal-monitors", 2.0, Some(&stalled));
        assert!(!channels.has_untold_notice());
        channels.report(&now, "terminal-monitors", 2.0, Some(&json!({"stalled":[]})));
        channels.report(&before, "terminal-monitors", 2.0, Some(&stalled));
        assert!(channels.has_untold_notice());
    }
    #[test]
    fn a_turn_that_was_told_of_a_pause_hears_no_second_notice() {
        let mut channels = WaitChannels::default();
        channels.note_told("terminal-monitors", ["m1"]);
        let stalled = json!({"stalled":[{"id":"m1","reason":"it is paused"}]});
        channels.report(&live(&[]), "terminal-monitors", 1.0, Some(&stalled));
        assert!(!channels.has_untold_notice());
    }
    #[test]
    fn a_vanished_channel_is_a_loss_until_something_takes_its_place() {
        let mut channels = WaitChannels::default();
        let before = live(&[("senpi-task", 2.0), ("terminal-monitors", 1.0)]);
        channels.report(&before, "senpi-task", 1.0, None);
        let now = live(&[("senpi-task", 1.0), ("terminal-monitors", 1.0)]);
        assert!(channels.has_loss(&now));
        assert!(!channels.has_loss(&before));
        assert_eq!(
            channels.take_notices(&now),
            ["senpi-task went from 2 to 1 live channels and delivered nothing."]
        );
        assert!(!channels.explain_losses(&now));
    }
}
