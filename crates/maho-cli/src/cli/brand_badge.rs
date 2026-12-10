//! The brand badge at the start of the footer status row.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §2. Release builds show a star, every
//! other build channel (candidate, dev, local dev installs) shows a cup. It is published on
//! `session_start` and again on every `agent_settled`, because a reload may clear statuses.
use maho_ext_api::{EventKind, EventResult, Extension, ExtensionApi, ExtensionUi};
use std::sync::Arc;

/// Status key the footer renders first and never folds.
pub const STATUS_KEY: &str = "  omo-native";

/// The badge text for a build channel.
pub fn badge_text(channel: &str) -> &'static str {
    if channel == "release" {
        "🌟 Maho Code"
    } else {
        "☕ Maho Code"
    }
}

/// Set the badge on `ui`.
pub fn publish(ui: &dyn ExtensionUi, channel: &str) {
    ui.set_status(STATUS_KEY, Some(badge_text(channel)));
}

/// `<builtin:brand-badge>`.
pub struct BrandBadge {
    pub channel: &'static str,
}

impl Default for BrandBadge {
    fn default() -> Self {
        Self {
            channel: crate::native_update::signature::release_channel(),
        }
    }
}

impl Extension for BrandBadge {
    fn register(&self, api: &mut ExtensionApi) {
        let channel = self.channel;
        for kind in [EventKind::SessionStart, EventKind::AgentSettled] {
            api.on(
                kind,
                Arc::new(move |_, ctx| {
                    Box::pin(async move {
                        publish(ctx.ui.as_ref(), channel);
                        Ok(EventResult::None)
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::{
        ComponentFactory, CustomUiOptions, ExtensionFuture, ExtensionUiDialogOptions,
        ExtensionWidgetOptions, JsonValue, NotificationType, Theme, UiFuture, WidgetContent,
    };
    use std::sync::Mutex;

    #[derive(Default)]
    struct StatusUi {
        sets: Mutex<Vec<(String, Option<String>)>>,
    }

    impl ExtensionUi for StatusUi {
        fn select<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn confirm<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn input<'a>(
            &'a self,
            _: &'a str,
            _: Option<&'a str>,
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn notify(&self, _: &str, _: NotificationType) {}
        fn set_status(&self, key: &str, text: Option<&str>) {
            self.sets
                .lock()
                .expect("status log")
                .push((key.to_owned(), text.map(str::to_owned)));
        }
        fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
        fn set_header(&self, _: Option<ComponentFactory>) {}
        fn set_footer(&self, _: Option<ComponentFactory>) {}
        fn set_title(&self, _: &str) {}
        fn paste_to_editor(&self, _: &str) {}
        fn set_editor_text(&self, _: &str) {}
        fn get_editor_text(&self) -> String {
            String::new()
        }
        fn custom(
            &self,
            _: ComponentFactory,
            _: CustomUiOptions,
        ) -> ExtensionFuture<'_, JsonValue> {
            Box::pin(async { Err("no custom UI".into()) })
        }
        fn theme(&self) -> Theme {
            Theme::default()
        }
    }

    #[test]
    fn a_release_build_shows_the_star() {
        let ui = StatusUi::default();
        publish(&ui, "release");
        assert_eq!(
            ui.sets.lock().expect("log").as_slice(),
            [(STATUS_KEY.to_owned(), Some("🌟 Maho Code".to_owned()))]
        );
    }

    #[test]
    fn dev_and_candidate_builds_show_the_cup() {
        assert_eq!(badge_text("dev"), "☕ Maho Code");
        assert_eq!(badge_text("candidate"), "☕ Maho Code");
    }

    #[test]
    fn every_publish_sets_the_badge_again() {
        let ui = StatusUi::default();
        publish(&ui, "dev");
        publish(&ui, "dev");
        let sets = ui.sets.lock().expect("log");
        assert_eq!(sets.len(), 2);
        assert!(
            sets.iter()
                .all(|(key, text)| key == STATUS_KEY && text.as_deref() == Some("☕ Maho Code"))
        );
    }
}
