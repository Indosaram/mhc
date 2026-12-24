use maho_core::agent_session::AgentSession;
use serde_json::{Value, json};

pub fn build_memory_report(session: &AgentSession, stamp: &str) -> Result<Value, String> {
    let resident = session.with_session_manager(|manager| manager.resident_store_stats());
    let mut report = json!({
        "sessionId":session.session_id(), "takenAt":stamp, "pid":std::process::id(),
        "kernels": kernel_listings(),
        "residentStore":{"entries":resident.blob_count,"approxBytes":resident.blob_bytes}
    });
    append_reporter_sections(&mut report, session.extension_memory_reporters());
    if let Some(totals) =
        maho_interactive::components::tool_execution_cache::tui_render_cache_totals()
    {
        report["tuiRenderCache"] = json!(totals);
    }
    if let Some(bytes) = maho_interactive::tui_renderer::previous_lines_bytes() {
        report["tui"] = json!({"previousLinesBytes": bytes});
    }
    if let Some(heap) = maho_tool_child::allocator::heap_stats() {
        report["heap"] = json!({
            "allocator": "jemalloc", "allocated": heap.allocated, "active": heap.active,
            "resident": heap.resident, "mapped": heap.mapped, "retained": heap.retained,
            "metadata": heap.metadata
        });
    }
    let footprint = maho_core::process_footprint::measure_own_footprint()
        .ok_or("The memory use of this process could not be read")?;
    report["main"] = json!({
        "footprint": {"bytes": footprint.bytes, "measure": footprint.measure.as_str()}
    });
    Ok(report)
}

fn append_reporter_sections(report: &mut Value, reporters: Vec<maho_ext_api::NamedMemoryReporter>) {
    let mut seen = std::collections::BTreeSet::new();
    let mut errors = serde_json::Map::new();
    for maho_ext_api::NamedMemoryReporter { name, reporter } in reporters {
        if maho_ext_api::RESERVED_MEMORY_REPORT_KEYS.contains(&name.as_str())
            || !seen.insert(name.clone())
        {
            continue;
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reporter())) {
            Ok(figures) => report[&name] = json!(figures),
            Err(error) => {
                let message = error
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| error.downcast_ref::<&str>().copied())
                    .unwrap_or("Memory reporter panicked with a non-string payload");
                errors.insert(name, json!(message));
            }
        }
    }
    if !errors.is_empty() {
        report["reporterErrors"] = Value::Object(errors);
    }
}

fn kernel_listings() -> Vec<Value> {
    maho_codemode::extension::kernel_registry::KERNEL_REGISTRY
        .list()
        .into_iter()
        .map(kernel_listing)
        .collect()
}

fn kernel_listing(kernel: maho_codemode::extension::kernel_registry::KernelListing) -> Value {
    let mut row = json!({
        "id":kernel.id, "sessionId":kernel.session_id, "language":kernel.language,
        "measure":kernel.measure, "stale":kernel.busy
    });
    if let Some(bytes) = kernel.last_live_bytes {
        row["lastLiveBytes"] = json!(bytes);
    }
    if let Some(pid) = kernel.pid {
        row["pid"] = json!(pid);
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_codemode::extension::kernel_registry::{KernelListing, KernelMeasure};
    use maho_codemode::tool::types::EvalLanguage;

    #[test]
    fn reporters_keep_first_name_and_cannot_replace_core_sections() {
        // Given
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let skipped = calls.clone();
        let ignored: maho_ext_api::MemoryReporter = std::sync::Arc::new(move || {
            skipped.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Default::default()
        });
        let mut report = json!({"sessionId": "session"});
        let mut reporters = vec![
            maho_ext_api::NamedMemoryReporter {
                name: "cache".into(),
                reporter: std::sync::Arc::new(|| [("bytes".into(), 41)].into()),
            },
            maho_ext_api::NamedMemoryReporter {
                name: "cache".into(),
                reporter: ignored.clone(),
            },
        ];
        reporters.extend(
            maho_ext_api::RESERVED_MEMORY_REPORT_KEYS
                .iter()
                .map(|name| maho_ext_api::NamedMemoryReporter {
                    name: (*name).into(),
                    reporter: ignored.clone(),
                }),
        );
        // When
        append_reporter_sections(&mut report, reporters);
        // Then
        assert_eq!(report["cache"], json!({"bytes": 41}));
        assert_eq!(report["sessionId"], "session");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(report.get("reporterErrors").is_none());
    }

    #[test]
    fn reporter_panic_keeps_first_failure_and_remaining_sections() {
        // Given
        let mut report = json!({});
        let reporters = vec![
            maho_ext_api::NamedMemoryReporter {
                name: "broken".into(),
                reporter: std::sync::Arc::new(|| panic!("reporter failed")),
            },
            maho_ext_api::NamedMemoryReporter {
                name: "broken".into(),
                reporter: std::sync::Arc::new(|| panic!("duplicate ran")),
            },
            maho_ext_api::NamedMemoryReporter {
                name: "healthy".into(),
                reporter: std::sync::Arc::new(|| [("bytes".into(), 0)].into()),
            },
        ];
        // When
        append_reporter_sections(&mut report, reporters);
        // Then
        assert!(report.get("broken").is_none());
        assert_eq!(
            report["reporterErrors"],
            json!({"broken": "reporter failed"})
        );
        assert_eq!(report["healthy"], json!({"bytes": 0}));
    }

    #[test]
    fn kernel_listing_preserves_unmeasured_state_and_busy_staleness() {
        // Given
        let kernel = KernelListing {
            id: "kernel".into(),
            session_id: "session".into(),
            language: EvalLanguage::Js,
            measure: KernelMeasure::Heap,
            last_live_bytes: None,
            busy: true,
            pid: None,
        };
        // When
        let row = kernel_listing(kernel);
        // Then
        assert_eq!(row["stale"], true);
        assert_eq!(row["sessionId"], "session");
        assert!(row.get("lastLiveBytes").is_none());
        assert!(row.get("liveBytes").is_none());
        assert!(row.get("busy").is_none());
        assert!(row.get("pid").is_none());
    }
}
