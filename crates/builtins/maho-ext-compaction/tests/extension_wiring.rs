use maho_ext_compaction::checkpoint_state::{get_latest_checkpoint, parse_checkpoint};
use maho_ext_compaction::extension_wiring::*;
use serde_json::json;
#[test]
fn abort_link_forwards_cancellation_and_drop_removes_subscription() {
    use maho_ai::utils::abort::AbortController;
    let source = AbortController::new();
    let target = AbortController::new();
    let link = link_abort_signal(Some(&source.signal()), &target).unwrap();
    source.abort(None);
    assert!(target.signal().aborted());
    drop(link);
    let source = AbortController::new();
    let target = AbortController::new();
    let link = link_abort_signal(Some(&source.signal()), &target).unwrap();
    drop(link);
    source.abort(None);
    assert!(!target.signal().aborted());
    assert!(link_abort_signal(Some(&source.signal()), &target).is_none());
    assert!(target.signal().aborted());
}
#[test]
fn pending_prompt_counts_utf16_and_images() {
    assert_eq!(estimate_pending_prompt_tokens(Some("😀abc"), 2), 2402);
}
#[test]
fn prompt_window_caps_output_reserve_at_half() {
    assert_eq!(get_prompt_context_window(100000., Some(80000.)), 50000.);
    assert_eq!(get_prompt_context_window(100000., Some(10000.)), 90000.);
    for max in [None, Some(0.), Some(f64::NAN)] {
        assert_eq!(get_prompt_context_window(100000., max), 100000.);
    }
}
#[test]
fn additional_usage_updates_percent_and_keeps_unknown_usage() {
    assert_eq!(
        with_additional_tokens(&json!({"tokens":50,"contextWindow":100,"percent":50}), 10.),
        json!({"tokens":60.,"contextWindow":100,"percent":60.})
    );
    let unknown = json!({"tokens":null,"contextWindow":100});
    assert_eq!(with_additional_tokens(&unknown, 10.), unknown);
}
#[test]
fn feedback_only_ends_unapplied_nonrejected_results() {
    assert!(compaction_feedback(true, "stale", false, None).is_none());
    assert!(compaction_feedback(false, "rejected", false, None).is_none());
    assert!(
        compaction_feedback(false, "stale", true, Some("timeout"))
            .expect("feedback")
            .get("errorMessage")
            .is_none()
    );
}
#[test]
fn checkpoint_window_includes_exact_sixty_seconds() {
    let entries = [
        json!({"type":"custom","customType":"compaction.agent-checkpoint","data":{"timestamp":1000}}),
    ];
    assert!(recent_checkpoint(get_latest_checkpoint(&entries), 61000.).is_some());
    assert!(recent_checkpoint(get_latest_checkpoint(&entries), 61001.).is_none());
}
#[test]
fn host_checkpoint_lookup_matches_the_entry_scan() {
    use maho_ext_api::{CustomDataPick, SessionEntry};
    use std::path::Path;
    // A host that only implements the listing: the default lookup must pick what the scan picks.
    struct Listing(Vec<serde_json::Value>);
    impl maho_ext_api::ToolSessionManager for Listing {
        fn session_id(&self) -> &str {
            "session"
        }
        fn session_file(&self) -> Option<&Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for Listing {
        fn get_entries(&self) -> Vec<SessionEntry> {
            self.0
                .iter()
                .map(|data| SessionEntry {
                    id: data["id"].as_str().unwrap_or_default().to_owned(),
                    parent_id: None,
                    timestamp: String::new(),
                    kind: data["type"].as_str().unwrap_or_default().to_owned(),
                    data: data.clone(),
                })
                .collect()
        }
        fn get_branch(&self) -> Vec<SessionEntry> {
            self.get_entries()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    let checkpoint = "compaction.agent-checkpoint";
    let listing = Listing(vec![
        json!({"type":"custom","id":"a","customType":checkpoint,"data":{"timestamp":1}}),
        json!({"type":"custom","id":"b","customType":"other","data":{"timestamp":2}}),
        json!({"type":"message","id":"c","customType":checkpoint,"data":{"timestamp":3}}),
        json!({"type":"custom","id":"d","customType":checkpoint,"data":"unparseable"}),
        json!({"type":"custom","id":"e","customType":checkpoint}),
    ]);
    let pick: &mut CustomDataPick<'_> = &mut |data: &serde_json::Value| parse_checkpoint(data);
    assert_eq!(
        maho_ext_api::SessionManager::find_latest_custom_data(&listing, checkpoint, pick),
        get_latest_checkpoint(&listing.0)
    );
    // The newest entries are skipped: an unparseable and a missing `data`, a `message`, another type.
    assert_eq!(
        get_latest_checkpoint(&listing.0),
        parse_checkpoint(&json!({"timestamp":1}))
    );
    assert!(get_latest_checkpoint(&listing.0).is_some());
}
#[test]
fn provider_failure_recovers_through_the_fallback_on_every_compaction_kind() {
    use maho_ext_compaction::deterministic_fallback::RequiredCompactionFallbackFailure as Failure;
    assert!(admits_deterministic_recovery(
        false,
        Failure::SummarizationProviderFailure
    ));
    assert!(admits_deterministic_recovery(
        false,
        Failure::UnsafeRetainedContent
    ));
    for failure in [
        Failure::SummarizationTimeout,
        Failure::UpstreamStreamTruncated,
        Failure::SummarizationOverflowExhausted,
        Failure::SummarizationEmptySummary,
    ] {
        assert!(!admits_deterministic_recovery(false, failure));
        assert!(admits_deterministic_recovery(true, failure));
    }
}
