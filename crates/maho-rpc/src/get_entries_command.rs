//! The one `get_entries` answer (senpi `get-entries-command.ts`): the range rules (`since`, `before`), the forward
//! (`limit`) and backward (`tail`, senpi#4267) pages and the byte budget (senpi#3534) are the same on every surface.
//!
//! senpi's page-walk hold of the full-history view (`holdEntryWalk`) has no counterpart: this port's session manager
//! keeps its entries resident, so there is no view to pin or release between pages.
use crate::get_entries_page::{
    EntryPageRequest, EntrySliceSource, current_response_byte_budget, entry_page_bounds,
    page_entries_from_end_range, page_entries_range,
};
use crate::rpc_types::{
    RPC_ERROR_ENTRY_NOT_FOUND, RPC_ERROR_INVALID_ARGUMENT, RPC_ERROR_RESPONSE_TOO_LARGE,
};
use serde_json::{Value, json};

/// The arguments of one `get_entries`.
#[derive(Debug, Clone, Default)]
pub struct GetEntriesArgs {
    pub since: Option<String>,
    pub before: Option<String>,
    pub page: EntryPageRequest,
}

/// A refused read: the message and its stable `errorCode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetEntriesRefusal {
    pub message: String,
    pub code: &'static str,
}

fn refuse(message: String, code: &'static str) -> GetEntriesRefusal {
    GetEntriesRefusal { message, code }
}

/// Answers `get_entries` over a session's entries in append order and its leaf id.
// PERF-DIVERGENCE(senpi get-entries-command.ts): accepts `EntrySliceSource` so `SessionManager`
// resolves `since`/`before` via O(1) `entry_index` and materializes only the requested page.
pub fn answer_get_entries<S: EntrySliceSource + ?Sized>(
    all: &S,
    leaf_id: Option<&str>,
    args: &GetEntriesArgs,
) -> Result<Value, GetEntriesRefusal> {
    let mut end = all.len();
    if let Some(before) = &args.before {
        end = all.position_by_id(before).ok_or_else(|| {
            refuse(
                format!("Entry not found: {before}"),
                RPC_ERROR_ENTRY_NOT_FOUND,
            )
        })?;
    }
    let mut start = 0;
    if let Some(since) = &args.since {
        start = all.position_by_id(since).ok_or_else(|| {
            refuse(
                format!("Entry not found: {since}"),
                RPC_ERROR_ENTRY_NOT_FOUND,
            )
        })? + 1;
    }
    let (start, end) = if start <= end { (start, end) } else { (0, 0) };
    let bounds = entry_page_bounds(&args.page)
        .map_err(|message| refuse(message, RPC_ERROR_INVALID_ARGUMENT))?;
    let project = maho_core::retry_fallback::usage_limit::describe_usage_limit_entry;
    let backward = bounds.tail.is_some();
    let (page, has_more, next_since, next_before, first_entry_bytes) = if backward {
        let page =
            page_entries_from_end_range(all, start, end, project, bounds.tail, bounds.max_bytes);
        (
            page.entries,
            page.has_more,
            None,
            page.next_before,
            page.first_entry_bytes,
        )
    } else {
        let page = page_entries_range(all, start, end, project, bounds.limit, bounds.max_bytes);
        (
            page.entries,
            page.has_more,
            page.next_since,
            None,
            page.first_entry_bytes,
        )
    };
    let budget = current_response_byte_budget();
    if first_entry_bytes > budget {
        let entry = if backward { page.last() } else { page.first() };
        let id = entry
            .and_then(|entry| entry["id"].as_str())
            .unwrap_or_default();
        return Err(refuse(
            format!(
                "Entry {id} alone is larger than one answer can carry ({budget} bytes), so it cannot be sent over RPC."
            ),
            RPC_ERROR_RESPONSE_TOO_LARGE,
        ));
    }
    if !bounds.paged && has_more {
        return Err(refuse(
            format!(
                "The session history is larger than one answer can carry ({budget} bytes). Read it in pages: pass limit or maxBytes, then since: nextSince until hasMore is false."
            ),
            RPC_ERROR_RESPONSE_TOO_LARGE,
        ));
    }
    let mut data = json!({"entries": page, "leafId": leaf_id});
    if bounds.paged {
        data["hasMore"] = has_more.into();
    }
    if let Some(next_since) = next_since {
        data["nextSince"] = next_since.into();
    }
    if let Some(next_before) = next_before {
        data["next_before"] = next_before.into();
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entries() -> Vec<Value> {
        (0..4)
            .map(|i| json!({"id":format!("e{i}"),"type":"custom"}))
            .collect()
    }
    #[test]
    fn before_and_tail_walk_backward() {
        let args = GetEntriesArgs {
            before: Some("e3".into()),
            page: EntryPageRequest {
                tail: Some(json!(2)),
                ..Default::default()
            },
            ..Default::default()
        };
        let data = answer_get_entries(&entries(), Some("e3"), &args).unwrap();
        assert_eq!(data["entries"].as_array().unwrap().len(), 2);
        assert_eq!(data["entries"][0]["id"], "e1");
        assert_eq!(data["next_before"], "e1");
        assert_eq!(data["hasMore"], true);
        assert_eq!(data["leafId"], "e3");
    }
    #[test]
    fn unknown_cursor_and_bad_bounds_are_coded() {
        let args = GetEntriesArgs {
            before: Some("nope".into()),
            ..Default::default()
        };
        assert_eq!(
            answer_get_entries(&entries(), None, &args)
                .unwrap_err()
                .code,
            RPC_ERROR_ENTRY_NOT_FOUND
        );
        let args = GetEntriesArgs {
            page: EntryPageRequest {
                limit: Some(json!(1)),
                tail: Some(json!(1)),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            answer_get_entries(&entries(), None, &args)
                .unwrap_err()
                .code,
            RPC_ERROR_INVALID_ARGUMENT
        );
    }
    #[test]
    fn an_unpaged_read_past_the_budget_is_refused() {
        let _budget = crate::get_entries_page::set_response_byte_budget_for_testing(40);
        let refused = answer_get_entries(&entries(), None, &GetEntriesArgs::default()).unwrap_err();
        assert_eq!(refused.code, RPC_ERROR_RESPONSE_TOO_LARGE);
        let since = GetEntriesArgs {
            since: Some("e0".into()),
            page: EntryPageRequest {
                limit: Some(json!(1)),
                ..Default::default()
            },
            ..Default::default()
        };
        let data = answer_get_entries(&entries(), None, &since).unwrap();
        assert_eq!(data["entries"][0]["id"], "e1");
        assert_eq!(data["nextSince"], "e1");
    }

    fn assert_snapshot_parity(
        manager: &maho_core::session_manager::SessionManager,
        all: &[Value],
        tail: usize,
        max_bytes: usize,
    ) {
        let state = json!({"isStreaming": false, "leafId": manager.leaf_id()});
        let (mut fast, _) =
            crate::get_snapshot::build_snapshot(state.clone(), manager, tail, max_bytes);
        let (mut baseline, _) = crate::get_snapshot::build_snapshot(state, all, tail, max_bytes);
        fast["markerId"] = Value::Null;
        baseline["markerId"] = Value::Null;
        assert_eq!(
            fast, baseline,
            "snapshot mismatch for tail={tail}, max_bytes={max_bytes}"
        );
    }

    #[test]
    fn parity_5000_entries_spilled_resident_store_and_20_page_backward_walk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager =
            maho_core::session_manager::SessionManager::create(&dir, Some(&dir), None);
        let big_payload = "A".repeat(40 * 1024);
        let mut ids = Vec::with_capacity(5_000);
        for i in 0..5_000usize {
            let content = if i % 500 == 0 {
                format!("big-{i}-{big_payload}")
            } else {
                format!("msg-{i}-payload-content")
            };
            let entry = manager.append_message(json!({
                "role": if i % 2 == 0 { "user" } else { "assistant" },
                "content": content,
                "timestamp": i as i64 + 1,
            }));
            ids.push(entry["id"].as_str().expect("entry id").to_owned());
        }
        // Force large strings to spill out of memory into resident-store blobs.
        manager.resident_store().spill_resident();

        let all = manager.entries();
        assert_eq!(all.len(), 5_000);
        assert_eq!(manager.entry_count(), 5_000);
        let leaf = manager.leaf_id();

        let check_ok = |args: &GetEntriesArgs| {
            let fast = answer_get_entries(&manager, leaf, args).expect("fast ok");
            let base = answer_get_entries(&all, leaf, args).expect("base ok");
            assert_eq!(fast, base, "mismatch for args={args:?}");
        };
        let check_err = |args: &GetEntriesArgs, expected_code: &str| {
            let fast = answer_get_entries(&manager, leaf, args).expect_err("fast err");
            let base = answer_get_entries(&all, leaf, args).expect_err("base err");
            assert_eq!(fast, base, "err mismatch for args={args:?}");
            assert_eq!(fast.code, expected_code);
        };

        // tail=50
        check_ok(&GetEntriesArgs {
            page: EntryPageRequest {
                tail: Some(json!(50)),
                ..Default::default()
            },
            ..Default::default()
        });
        // since == leaf (O(1) empty fast path)
        check_ok(&GetEntriesArgs {
            since: leaf.map(str::to_owned),
            page: EntryPageRequest {
                limit: Some(json!(50)),
                ..Default::default()
            },
            ..Default::default()
        });
        // since + limit in middle (including spilled entry at 2500)
        check_ok(&GetEntriesArgs {
            since: Some(ids[2495].clone()),
            page: EntryPageRequest {
                limit: Some(json!(20)),
                ..Default::default()
            },
            ..Default::default()
        });
        // before + tail
        check_ok(&GetEntriesArgs {
            before: Some(ids[2505].clone()),
            page: EntryPageRequest {
                tail: Some(json!(20)),
                ..Default::default()
            },
            ..Default::default()
        });
        // since + before + limit
        check_ok(&GetEntriesArgs {
            since: Some(ids[1000].clone()),
            before: Some(ids[1050].clone()),
            page: EntryPageRequest {
                limit: Some(json!(30)),
                ..Default::default()
            },
        });
        // since + tail
        check_ok(&GetEntriesArgs {
            since: Some(ids[4900].clone()),
            page: EntryPageRequest {
                tail: Some(json!(25)),
                ..Default::default()
            },
            ..Default::default()
        });
        // Tight max_bytes cap (forward & backward)
        check_ok(&GetEntriesArgs {
            since: Some(ids[498].clone()),
            page: EntryPageRequest {
                max_bytes: Some(json!(2048)),
                ..Default::default()
            },
            ..Default::default()
        });
        check_ok(&GetEntriesArgs {
            before: Some(ids[505].clone()),
            page: EntryPageRequest {
                tail: Some(json!(50)),
                max_bytes: Some(json!(2048)),
                ..Default::default()
            },
            ..Default::default()
        });
        // Oversized single entry: max_bytes=1 still takes 1 entry when within response budget
        check_ok(&GetEntriesArgs {
            since: Some(ids[499].clone()),
            page: EntryPageRequest {
                max_bytes: Some(json!(1)),
                ..Default::default()
            },
            ..Default::default()
        });
        // Oversized single entry past response budget -> RPC_ERROR_RESPONSE_TOO_LARGE
        {
            let _budget = crate::get_entries_page::set_response_byte_budget_for_testing(512);
            check_err(
                &GetEntriesArgs {
                    since: Some(ids[499].clone()),
                    page: EntryPageRequest {
                        limit: Some(json!(1)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                RPC_ERROR_RESPONSE_TOO_LARGE,
            );
            check_err(
                &GetEntriesArgs {
                    before: Some(ids[501].clone()),
                    page: EntryPageRequest {
                        tail: Some(json!(1)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                RPC_ERROR_RESPONSE_TOO_LARGE,
            );
        }
        // Unknown since / before IDs
        check_err(
            &GetEntriesArgs {
                since: Some("missing-since-id".into()),
                ..Default::default()
            },
            RPC_ERROR_ENTRY_NOT_FOUND,
        );
        check_err(
            &GetEntriesArgs {
                before: Some("missing-before-id".into()),
                ..Default::default()
            },
            RPC_ERROR_ENTRY_NOT_FOUND,
        );
        // Invalid limit + tail combination
        check_err(
            &GetEntriesArgs {
                page: EntryPageRequest {
                    limit: Some(json!(10)),
                    tail: Some(json!(10)),
                    ..Default::default()
                },
                ..Default::default()
            },
            RPC_ERROR_INVALID_ARGUMENT,
        );

        // get_snapshot parity (default tail=100, tail=0, tight max_bytes)
        assert_snapshot_parity(&manager, &all, 100, 8 * 1024 * 1024);
        assert_snapshot_parity(&manager, &all, 0, 8 * 1024 * 1024);
        assert_snapshot_parity(&manager, &all, 100, 4096);

        // Full 20-page backward walk (250 entries/page * 20 pages = 5,000 entries)
        let mut before: Option<String> = None;
        let mut pages = 0usize;
        let mut collected_ids = Vec::with_capacity(5_000);
        loop {
            let args = GetEntriesArgs {
                before: before.clone(),
                page: EntryPageRequest {
                    tail: Some(json!(250)),
                    ..Default::default()
                },
                ..Default::default()
            };
            let fast = answer_get_entries(&manager, leaf, &args).expect("fast walk page");
            let base = answer_get_entries(&all, leaf, &args).expect("base walk page");
            assert_eq!(fast, base, "backward walk mismatch at page {pages}");
            pages += 1;
            let page_entries = fast["entries"].as_array().expect("entries array");
            for entry in page_entries.iter().rev() {
                collected_ids.push(entry["id"].as_str().expect("id").to_owned());
            }
            if fast["hasMore"] == Value::Bool(false) {
                break;
            }
            before = fast["next_before"].as_str().map(str::to_owned);
            assert!(before.is_some(), "expected next_before while hasMore=true");
        }
        assert_eq!(pages, 20);
        collected_ids.reverse();
        assert_eq!(collected_ids, ids);
    }

    #[test]
    fn parity_compacted_trimmed_mirror_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager =
            maho_core::session_manager::SessionManager::create(&dir, Some(&dir), None);
        let big_payload = "B".repeat(40 * 1024);
        let mut ids = Vec::new();
        for i in 0..400usize {
            let content = if i % 100 == 0 {
                format!("pre-{i}-{big_payload}")
            } else {
                format!("pre-msg-{i}")
            };
            let entry = manager.append_message(json!({
                "role": if i % 2 == 0 { "user" } else { "assistant" },
                "content": content,
                "timestamp": i as i64 + 1,
            }));
            ids.push(entry["id"].as_str().expect("id").to_owned());
        }
        // Compact keeping from index 350 onward -> trims pre-compaction messages from mirror.
        let compaction = manager.append_compaction(
            "summary of first 350 messages",
            &ids[350],
            12_345,
            None,
            None,
            None,
        );
        ids.push(compaction["id"].as_str().expect("compaction id").to_owned());
        // Append 199 post-compaction entries (verbatim tail in mirror).
        for i in 0..199usize {
            let content = if i % 50 == 0 {
                format!("post-{i}-{big_payload}")
            } else {
                format!("post-msg-{i}")
            };
            let entry = manager.append_message(json!({
                "role": "assistant",
                "content": content,
                "timestamp": 10_000 + i as i64,
            }));
            ids.push(entry["id"].as_str().expect("id").to_owned());
        }
        manager.resident_store().spill_resident();

        let all = manager.entries();
        assert_eq!(all.len(), 600);
        assert_eq!(manager.entry_count(), 600);
        let leaf = manager.leaf_id();

        let check_ok = |args: &GetEntriesArgs| {
            let fast = answer_get_entries(&manager, leaf, args).expect("fast ok");
            let base = answer_get_entries(&all, leaf, args).expect("base ok");
            assert_eq!(fast, base, "trimmed parity mismatch for args={args:?}");
        };

        // 1. since == leaf (O(1) post-trim tail fast path)
        check_ok(&GetEntriesArgs {
            since: leaf.map(str::to_owned),
            page: EntryPageRequest {
                limit: Some(json!(50)),
                ..Default::default()
            },
            ..Default::default()
        });
        // 2. tail entirely inside post-trim verbatim tail
        check_ok(&GetEntriesArgs {
            page: EntryPageRequest {
                tail: Some(json!(50)),
                ..Default::default()
            },
            ..Default::default()
        });
        // 3. tail straddling compaction boundary into pre-trim history
        check_ok(&GetEntriesArgs {
            page: EntryPageRequest {
                tail: Some(json!(260)),
                ..Default::default()
            },
            ..Default::default()
        });
        // 4. before in pre-trim dropped history
        check_ok(&GetEntriesArgs {
            before: Some(ids[120].clone()),
            page: EntryPageRequest {
                tail: Some(json!(40)),
                ..Default::default()
            },
            ..Default::default()
        });
        // 5. since in pre-trim history straddling into post-trim tail
        check_ok(&GetEntriesArgs {
            since: Some(ids[380].clone()),
            page: EntryPageRequest {
                limit: Some(json!(60)),
                ..Default::default()
            },
            ..Default::default()
        });
        // 6. since in post-trim tail
        check_ok(&GetEntriesArgs {
            since: Some(ids[550].clone()),
            page: EntryPageRequest {
                limit: Some(json!(30)),
                ..Default::default()
            },
            ..Default::default()
        });
        // 7. get_snapshot (tail-only and straddling compaction)
        assert_snapshot_parity(&manager, &all, 50, 8 * 1024 * 1024);
        assert_snapshot_parity(&manager, &all, 300, 8 * 1024 * 1024);

        // 8. Full 20-page backward walk across the entire 600-entry compacted session
        let mut before: Option<String> = None;
        let mut pages = 0usize;
        let mut collected_ids = Vec::with_capacity(600);
        loop {
            let args = GetEntriesArgs {
                before: before.clone(),
                page: EntryPageRequest {
                    tail: Some(json!(30)),
                    ..Default::default()
                },
                ..Default::default()
            };
            let fast = answer_get_entries(&manager, leaf, &args).expect("fast walk");
            let base = answer_get_entries(&all, leaf, &args).expect("base walk");
            assert_eq!(fast, base, "trimmed backward walk mismatch at page {pages}");
            pages += 1;
            for entry in fast["entries"].as_array().expect("entries").iter().rev() {
                collected_ids.push(entry["id"].as_str().expect("id").to_owned());
            }
            if fast["hasMore"] == Value::Bool(false) {
                break;
            }
            before = fast["next_before"].as_str().map(str::to_owned);
        }
        assert_eq!(pages, 20);
        collected_ids.reverse();
        assert_eq!(collected_ids, ids);
    }
}
