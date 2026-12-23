use std::collections::BTreeMap;

use maho_interactive::components::assistant_render_descriptors::{
    AssistantRenderDescriptorOptions, DescriptorKind, create_assistant_render_descriptors,
};
use maho_interactive::theme::{ColorMode, Theme};
use serde_json::Value;

fn theme() -> Theme {
    Theme::builtin("dark", ColorMode::Color256).expect("builtin theme")
}

fn overrides_of(value: &Value) -> BTreeMap<usize, bool> {
    value
        .as_array()
        .expect("overrides")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("pair");
            (
                pair[0].as_u64().expect("index") as usize,
                pair[1].as_bool().expect("open"),
            )
        })
        .collect()
}

fn fixtures() -> Vec<Value> {
    serde_json::from_str(include_str!("golden/components32-descriptors.json"))
        .expect("pinned fixture")
}

fn kind_name(kind: DescriptorKind) -> &'static str {
    match kind {
        DescriptorKind::Spacer => "spacer",
        DescriptorKind::TextMarkdown => "text-md",
        DescriptorKind::ThinkingMarkdown => "thinking-md",
        DescriptorKind::ThinkingLabel => "thinking-label",
        DescriptorKind::ProviderNativeSummary => "provider-native-summary",
        DescriptorKind::ProviderNativeBody => "provider-native-body",
        DescriptorKind::ErrorText => "error-text",
        DescriptorKind::StatusText => "status-text",
        DescriptorKind::HandoffLine => "handoff-line",
        DescriptorKind::HandoffBody => "handoff-body",
    }
}

#[test]
fn assistant_render_descriptors_match_pinned_senpi_for_every_branch() {
    let theme = theme();
    for case in fixtures() {
        let name = case["name"].as_str().expect("name");
        let message = &case["message"];
        let options = &case["options"];
        let overrides: BTreeMap<usize, bool> =
            overrides_of(&options["thinkingVisibilityOverrides"]);
        let handoff_overrides: BTreeMap<usize, bool> =
            overrides_of(&options["handoffOpenOverrides"]);
        let descriptors = create_assistant_render_descriptors(
            message,
            &AssistantRenderDescriptorOptions {
                expanded: options["expanded"].as_bool().expect("expanded"),
                provider_error_owned: options["providerErrorOwned"]
                    .as_bool()
                    .expect("providerErrorOwned"),
                hidden_thinking_label: options["hiddenThinkingLabel"]
                    .as_str()
                    .expect("hiddenThinkingLabel"),
                hide_thinking_block: options["hideThinkingBlock"]
                    .as_bool()
                    .expect("hideThinkingBlock"),
                thinking_visibility_overrides: &overrides,
                handoff_open_overrides: &handoff_overrides,
                has_tool_calls: options["hasToolCalls"].as_bool().expect("hasToolCalls"),
            },
            &theme,
        );
        let actual: Vec<Value> = descriptors
            .iter()
            .map(|descriptor| {
                let mut value = serde_json::json!({ "kind": kind_name(descriptor.kind), "text": descriptor.text });
                if let Some(run) = descriptor.thinking_run {
                    value["thinkingRun"] = serde_json::json!(run);
                }
                if let Some(block) = descriptor.handoff_block {
                    value["handoffBlock"] = serde_json::json!(block);
                }
                value
            })
            .collect();
        let expected = case["descriptors"].as_array().expect("descriptors").clone();
        assert_eq!(actual, expected, "descriptors for {name}");
    }
}

fn aborted_kinds(abort_source: Option<&str>) -> Vec<(DescriptorKind, String)> {
    let mut message = serde_json::json!({
        "role": "assistant",
        "content": [],
        "stopReason": "aborted",
        "errorMessage": "Paused to compact the conversation",
    });
    if let Some(source) = abort_source {
        message["abortSource"] = serde_json::json!(source);
    }
    let none = BTreeMap::new();
    create_assistant_render_descriptors(
        &message,
        &AssistantRenderDescriptorOptions {
            expanded: false,
            provider_error_owned: false,
            hidden_thinking_label: "",
            hide_thinking_block: false,
            thinking_visibility_overrides: &none,
            handoff_open_overrides: &none,
            has_tool_calls: false,
        },
        &theme(),
    )
    .into_iter()
    .map(|descriptor| (descriptor.kind, descriptor.text))
    .collect()
}

/// senpi#4172: a compaction pause renders as a muted status line, not an error.
#[test]
fn a_compaction_pause_renders_as_a_muted_status_not_an_error() {
    let theme = theme();
    let paused = aborted_kinds(Some("compaction"));
    assert_eq!(
        paused,
        [
            (DescriptorKind::Spacer, String::new()),
            (
                DescriptorKind::StatusText,
                theme.fg(
                    maho_interactive::theme::ThemeColor::Muted,
                    "Paused to compact the conversation"
                )
            ),
        ]
    );
    // So does a stream-rule interruption, whatever its text.
    let interrupted = aborted_kinds(Some("stream_rule"));
    assert_eq!(interrupted, paused);
    // Any other abort keeps its error line.
    let stopped = aborted_kinds(None);
    assert!(
        stopped
            .iter()
            .any(|(kind, _)| *kind == DescriptorKind::ErrorText)
    );
    assert!(
        !stopped
            .iter()
            .any(|(kind, _)| *kind == DescriptorKind::StatusText)
    );
}
