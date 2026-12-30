use maho_codemode::output::streaming_output::*;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn tail_totals_are_exact() {
    let mut sink = OutputSink::new(OutputSinkOptions {
        spill_threshold: 5,
        ..Default::default()
    });
    sink.push("abc", 0).await.unwrap();
    sink.push("def", 0).await.unwrap();
    let summary = sink.dump(None).await.unwrap();
    assert_eq!(summary.output, "bcdef");
    assert!(summary.truncated);
    assert_eq!(
        (
            summary.total_lines,
            summary.total_bytes,
            summary.output_lines,
            summary.output_bytes
        ),
        (1, 6, 1, 5)
    );
}

#[tokio::test]
async fn head_and_tail_keep_one_gap() {
    let mut sink = OutputSink::new(OutputSinkOptions {
        spill_threshold: 6,
        head_bytes: 6,
        ..Default::default()
    });
    sink.push(
        &(0..12)
            .map(|i| format!("L{i}"))
            .collect::<Vec<_>>()
            .join("\n"),
        0,
    )
    .await
    .unwrap();
    let summary = sink.dump(None).await.unwrap();
    assert!(summary.output.starts_with("L0\n"));
    assert!(summary.output.ends_with("L11"));
    assert_eq!(summary.output.matches("elided").count(), 1);
    assert!(summary.elided_bytes.unwrap() > 0);
    assert!(summary.elided_lines.unwrap() > 0);
}

#[tokio::test]
async fn split_columns_clamp_once() {
    let mut sink = OutputSink::new(OutputSinkOptions {
        max_columns: 4,
        spill_threshold: 100,
        ..Default::default()
    });
    sink.push("ab", 0).await.unwrap();
    sink.push("cdefgh\nnext", 0).await.unwrap();
    let summary = sink.dump(None).await.unwrap();
    assert_eq!(summary.output, "abcd…\nnext");
    assert_eq!(summary.column_truncated_lines, Some(1));
    assert_eq!(summary.column_dropped_bytes, Some(4));
    assert_eq!(summary.total_bytes, 13);
}

async fn mirrored(
    input: &str,
    chunks: &[&str],
    max_columns: usize,
    spill_threshold: usize,
) -> std::io::Result<OutputSummary> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("artifact.log");
    let mut sink = OutputSink::new(OutputSinkOptions {
        artifact_path: Some(path.clone()),
        max_columns,
        spill_threshold,
        ..Default::default()
    });
    for chunk in chunks {
        sink.push(chunk, 0).await?;
    }
    let summary = sink.dump(None).await?;
    assert_eq!(tokio::fs::read_to_string(&path).await?, input);
    assert_eq!(summary.artifact_id.as_ref(), Some(&path));
    Ok(summary)
}

#[tokio::test]
async fn column_cap_mirrors_raw_before_spill() {
    let input = format!("{}\n", "x".repeat(50));
    let summary = mirrored(&input, &[&input], 8, 50 * 1024).await.unwrap();
    assert_eq!(summary.output, "xxxxxxxx…\n");
    assert_eq!(summary.column_dropped_bytes, Some(42));
}

#[tokio::test]
async fn split_utf8_is_preserved_in_artifact() {
    let input = format!("{}\n", "가".repeat(20));
    let summary = mirrored(&input, &[&input[..21], &input[21..]], 8, 50 * 1024)
        .await
        .unwrap();
    assert!(summary.truncated);
    assert_eq!(summary.column_truncated_lines, Some(1));
    assert!(!summary.output.contains('\u{fffd}'));
}

#[tokio::test]
async fn narrow_gap_mirrors_raw() {
    let input = format!("{}\n", "x".repeat(770));
    let summary = mirrored(&input, &[&input], 768, 50 * 1024).await.unwrap();
    assert_eq!(summary.column_dropped_bytes, Some(2));
}

#[tokio::test]
async fn throttled_preview_flushes_pending_data() {
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let output = chunks.clone();
    let mut sink = OutputSink::new(OutputSinkOptions {
        chunk_throttle_ms: 60_000,
        on_chunk: Some(Arc::new(move |chunk| {
            output.lock().unwrap().push(chunk.to_owned())
        })),
        ..Default::default()
    });
    for chunk in ["a", "b", "c"] {
        sink.push(chunk, 100_000).await.unwrap();
    }
    assert_eq!(sink.dump(None).await.unwrap().output, "abc");
    assert_eq!(*chunks.lock().unwrap(), ["a", "bc"]);
}

#[tokio::test]
async fn threshold_spill_keeps_complete_stream() {
    let summary = mirrored("abcdef", &["abc", "def"], 0, 5).await.unwrap();
    assert!(summary.truncated);
}

#[tokio::test]
async fn exact_threshold_does_not_create_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("small.log");
    let mut sink = OutputSink::new(OutputSinkOptions {
        artifact_path: Some(path.clone()),
        spill_threshold: 5,
        ..Default::default()
    });
    sink.push("abcde", 0).await.unwrap();
    let summary = sink.dump(None).await.unwrap();
    assert!(!path.exists());
    assert!(!summary.truncated);
    assert!(summary.artifact_id.is_none());
}

#[tokio::test]
async fn dump_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("idempotent.log");
    let mut sink = OutputSink::new(OutputSinkOptions {
        artifact_path: Some(path.clone()),
        spill_threshold: 3,
        ..Default::default()
    });
    sink.push("abcdef", 0).await.unwrap();
    let first = sink.dump(Some("first")).await.unwrap();
    assert_eq!(sink.dump(Some("second")).await.unwrap(), first);
    assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), "abcdef");
}

#[tokio::test]
async fn empty_output_has_zero_totals() {
    let mut sink = OutputSink::new(OutputSinkOptions::default());
    sink.push("", 0).await.unwrap();
    let summary = sink.dump(None).await.unwrap();
    assert_eq!(summary.total_lines, 0);
    assert_eq!(summary.output_bytes, 0);
}

#[tokio::test]
async fn artifact_errors_propagate() {
    let dir = tempfile::tempdir().unwrap();
    let mut sink = OutputSink::new(OutputSinkOptions {
        artifact_path: Some(dir.path().into()),
        spill_threshold: 0,
        ..Default::default()
    });
    assert!(sink.push("x", 0).await.is_err());
}

#[tokio::test]
#[ignore]
async fn bench_output_sink_spill_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lines: Vec<String> = (0..100_000)
        .map(|i| {
            format!(
                "2026-01-01T00:00:00.000Z INFO worker=eval step={i:06} status=ok payload=abcdefghij123456\n"
            )
        })
        .collect();

    for &(label, count) in &[
        ("normal_2k", 2_000usize),
        ("medium_20k", 20_000usize),
        ("huge_100k", 100_000usize),
    ] {
        let total_bytes: usize = lines[..count].iter().map(String::len).sum();
        let mut before_ms = Vec::new();
        let mut after_ms = Vec::new();
        for run in 0..3 {
            let before_path = dir.path().join(format!("{label}_before_{run}.log"));
            let start = std::time::Instant::now();
            let mut old_sink = legacy_unbuffered::UnbufferedOutputSink::new(OutputSinkOptions {
                artifact_path: Some(before_path.clone()),
                ..Default::default()
            });
            for line in &lines[..count] {
                old_sink.push(line, 0).await.expect("legacy push");
            }
            let old_summary = old_sink.dump(None).await.expect("legacy dump");
            before_ms.push(start.elapsed().as_secs_f64() * 1000.0);

            let after_path = dir.path().join(format!("{label}_after_{run}.log"));
            let start = std::time::Instant::now();
            let mut new_sink = OutputSink::new(OutputSinkOptions {
                artifact_path: Some(after_path.clone()),
                ..Default::default()
            });
            for line in &lines[..count] {
                new_sink.push(line, 0).await.expect("push");
            }
            let new_summary = new_sink.dump(None).await.expect("dump");
            after_ms.push(start.elapsed().as_secs_f64() * 1000.0);

            assert_eq!(old_summary.output, new_summary.output);
            assert_eq!(old_summary.total_bytes, new_summary.total_bytes);
            assert_eq!(old_summary.total_lines, new_summary.total_lines);
            assert_eq!(old_summary.truncated, new_summary.truncated);
            assert_eq!(
                tokio::fs::metadata(&before_path)
                    .await
                    .expect("before metadata")
                    .len(),
                total_bytes as u64
            );
            assert_eq!(
                tokio::fs::metadata(&after_path)
                    .await
                    .expect("after metadata")
                    .len(),
                total_bytes as u64
            );
            let _ = tokio::fs::remove_file(&before_path).await;
            let _ = tokio::fs::remove_file(&after_path).await;
        }
        before_ms.sort_by(|a, b| a.total_cmp(b));
        after_ms.sort_by(|a, b| a.total_cmp(b));
        let before_med = before_ms[before_ms.len() / 2];
        let after_med = after_ms[after_ms.len() / 2];
        println!(
            "BENCH {label} ({count} lines, {total_bytes} bytes): before={before_med:.3} ms after={after_med:.3} ms speedup={:.2}x",
            before_med / after_med
        );
    }
}

#[tokio::test]
async fn buffered_sink_matches_unbuffered_parity_across_spill_and_clamping() {
    let dir = tempfile::tempdir().expect("tempdir");
    let multi_block: Vec<String> = (0..2_500)
        .map(|i| format!("line-{i:04}: {}\n", "a".repeat(70)))
        .collect();
    let trailing_inside_buf: Vec<String> = (0..700)
        .map(|i| format!("tail-{i:04}: {}\n", "b".repeat(75)))
        .collect();
    let utf8_wide = format!("{}\n", "가".repeat(30));

    struct Case {
        name: &'static str,
        chunks: Vec<String>,
        spill_threshold: usize,
        head_bytes: usize,
        max_columns: usize,
        notice: Option<&'static str>,
    }

    let cases = [
        Case {
            name: "below_threshold",
            chunks: vec!["hello\n".into(), "world\n".into()],
            spill_threshold: 100,
            head_bytes: 0,
            max_columns: 0,
            notice: None,
        },
        Case {
            name: "exact_threshold",
            chunks: vec!["12345".into(), "67890".into()],
            spill_threshold: 10,
            head_bytes: 0,
            max_columns: 0,
            notice: None,
        },
        Case {
            name: "spill_with_tail_inside_bufwriter",
            chunks: trailing_inside_buf,
            spill_threshold: DEFAULT_MAX_BYTES,
            head_bytes: 0,
            max_columns: 0,
            notice: Some("truncated"),
        },
        Case {
            name: "multi_block_with_head_elision",
            chunks: multi_block,
            spill_threshold: DEFAULT_MAX_BYTES,
            head_bytes: 4096,
            max_columns: 40,
            notice: None,
        },
        Case {
            name: "utf8_column_clamp_before_spill",
            chunks: vec![utf8_wide[..21].into(), utf8_wide[21..].into()],
            spill_threshold: DEFAULT_MAX_BYTES,
            head_bytes: 0,
            max_columns: 12,
            notice: None,
        },
    ];

    for case in cases {
        let old_path = dir.path().join(format!("{}_old.log", case.name));
        let new_path = dir.path().join(format!("{}_new.log", case.name));
        let mut old_sink = legacy_unbuffered::UnbufferedOutputSink::new(OutputSinkOptions {
            artifact_path: Some(old_path.clone()),
            spill_threshold: case.spill_threshold,
            head_bytes: case.head_bytes,
            max_columns: case.max_columns,
            ..Default::default()
        });
        let mut new_sink = OutputSink::new(OutputSinkOptions {
            artifact_path: Some(new_path.clone()),
            spill_threshold: case.spill_threshold,
            head_bytes: case.head_bytes,
            max_columns: case.max_columns,
            ..Default::default()
        });
        for chunk in &case.chunks {
            old_sink.push(chunk, 0).await.expect("old push");
            new_sink.push(chunk, 0).await.expect("new push");
        }
        let mut old_summary = old_sink.dump(case.notice).await.expect("old dump");
        let mut new_summary = new_sink.dump(case.notice).await.expect("new dump");

        assert_eq!(
            old_summary.artifact_id.is_some(),
            new_summary.artifact_id.is_some(),
            "case {}",
            case.name
        );
        if old_summary.artifact_id.is_some() {
            let old_bytes = tokio::fs::read(&old_path).await.expect("read old artifact");
            let new_bytes = tokio::fs::read(&new_path).await.expect("read new artifact");
            assert_eq!(old_bytes, new_bytes, "artifact bytes for {}", case.name);
        } else {
            assert!(!old_path.exists());
            assert!(!new_path.exists());
        }
        old_summary.artifact_id = None;
        new_summary.artifact_id = None;
        assert_eq!(old_summary, new_summary, "summary for {}", case.name);
    }
}

mod legacy_unbuffered {
    use maho_codemode::output::{
        output_meta::format_middle_elision_marker,
        streaming_output::{
            DEFAULT_MAX_LINES, OutputSinkOptions, OutputSummary, TruncationOptions, truncate_tail,
        },
        streaming_output_buffer::{TailBuffer, truncate_head_bytes},
    };
    use tokio::io::AsyncWriteExt;

    fn line_count(text: &str) -> usize {
        if text.is_empty() {
            0
        } else {
            text.bytes().filter(|byte| *byte == b'\n').count() + 1
        }
    }

    pub struct UnbufferedOutputSink {
        options: OutputSinkOptions,
        tail: TailBuffer,
        head: String,
        total_newlines: usize,
        total_bytes: usize,
        saw_data: bool,
        truncated: bool,
        current_line_bytes: usize,
        column_capped: bool,
        column_dropped_bytes: usize,
        column_truncated_lines: usize,
        before_spill: String,
        file: Option<tokio::fs::File>,
        summary: Option<OutputSummary>,
    }

    impl UnbufferedOutputSink {
        pub fn new(options: OutputSinkOptions) -> Self {
            let tail = TailBuffer::new(options.spill_threshold);
            Self {
                options,
                tail,
                head: String::new(),
                total_newlines: 0,
                total_bytes: 0,
                saw_data: false,
                truncated: false,
                current_line_bytes: 0,
                column_capped: false,
                column_dropped_bytes: 0,
                column_truncated_lines: 0,
                before_spill: String::new(),
                file: None,
                summary: None,
            }
        }

        pub async fn push(&mut self, chunk: &str, _now_ms: u64) -> std::io::Result<()> {
            if chunk.is_empty() {
                return Ok(());
            }
            self.total_bytes += chunk.len();
            self.total_newlines += chunk.bytes().filter(|byte| *byte == b'\n').count();
            self.saw_data = true;
            let dropped_before = self.column_dropped_bytes;
            let retained = if self.options.max_columns > 0 {
                self.clamp_columns(chunk)
            } else {
                chunk.into()
            };
            self.mirror_raw(chunk, self.column_dropped_bytes > dropped_before)
                .await?;
            self.retain(&retained);
            Ok(())
        }

        async fn mirror_raw(
            &mut self,
            chunk: &str,
            column_cap_dropped: bool,
        ) -> std::io::Result<()> {
            let Some(path) = &self.options.artifact_path else {
                return Ok(());
            };
            if let Some(file) = &mut self.file {
                return file.write_all(chunk.as_bytes()).await;
            }
            if !column_cap_dropped && self.total_bytes <= self.options.spill_threshold {
                self.before_spill.push_str(chunk);
                return Ok(());
            }
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let mut file = tokio::fs::File::create(path).await?;
            file.write_all(self.before_spill.as_bytes()).await?;
            self.before_spill.clear();
            file.write_all(chunk.as_bytes()).await?;
            self.file = Some(file);
            Ok(())
        }

        fn retain(&mut self, text: &str) {
            let mut tail_text = text;
            if self.head.len() < self.options.head_bytes {
                let head = truncate_head_bytes(text, self.options.head_bytes - self.head.len());
                self.head.push_str(head.text);
                tail_text = &text[head.text.len()..];
            }
            self.tail.append(tail_text);
            if self.total_bytes - self.column_dropped_bytes > self.head.len() + self.tail.bytes() {
                self.truncated = true;
            }
        }

        fn clamp_columns(&mut self, chunk: &str) -> String {
            let mut output = String::new();
            for segment in chunk.split_inclusive('\n') {
                let newline = segment.ends_with('\n');
                let segment = segment.strip_suffix('\n').unwrap_or(segment);
                if !segment.is_empty() {
                    if self.column_capped {
                        self.column_dropped_bytes += segment.len();
                    } else {
                        let kept = truncate_head_bytes(
                            segment,
                            self.options
                                .max_columns
                                .saturating_sub(self.current_line_bytes),
                        );
                        output.push_str(kept.text);
                        self.current_line_bytes += kept.bytes;
                        if kept.bytes < segment.len() {
                            output.push('…');
                            self.column_dropped_bytes += segment.len() - kept.bytes;
                            self.column_truncated_lines += 1;
                            self.column_capped = true;
                            self.truncated = true;
                        }
                    }
                }
                if newline {
                    output.push('\n');
                    self.current_line_bytes = 0;
                    self.column_capped = false;
                }
            }
            output
        }

        pub async fn dump(&mut self, notice: Option<&str>) -> std::io::Result<OutputSummary> {
            if let Some(summary) = &self.summary {
                return Ok(summary.clone());
            }
            let artifact_id = if let Some(mut file) = self.file.take() {
                file.flush().await?;
                file.shutdown().await?;
                self.options.artifact_path.clone()
            } else {
                None
            };
            let mut tail = self.tail.text().to_owned();
            if line_count(&tail) > DEFAULT_MAX_LINES {
                tail = truncate_tail(
                    &tail,
                    TruncationOptions {
                        max_lines: DEFAULT_MAX_LINES,
                        max_bytes: usize::MAX,
                    },
                )
                .content;
                self.truncated = true;
            }
            let total_lines = if self.saw_data {
                self.total_newlines + 1
            } else {
                0
            };
            let effective_bytes = self.total_bytes.saturating_sub(self.column_dropped_bytes);
            let mut body = format!("{}{tail}", self.head);
            let mut elided_bytes = None;
            let mut elided_lines = None;
            if !self.head.is_empty() && effective_bytes > self.head.len() + tail.len() {
                let bytes = effective_bytes - self.head.len() - tail.len();
                let lines = total_lines.saturating_sub(line_count(&self.head) + line_count(&tail));
                elided_bytes = Some(bytes);
                elided_lines = Some(lines);
                body = format!(
                    "{}{}{}{}{tail}",
                    self.head,
                    if self.head.ends_with('\n') { "" } else { "\n" },
                    format_middle_elision_marker(lines, bytes),
                    if tail.is_empty() || tail.starts_with('\n') {
                        ""
                    } else {
                        "\n"
                    }
                );
                self.truncated = true;
            }
            let summary = OutputSummary {
                output: notice.map_or_else(|| body.clone(), |notice| format!("[{notice}]\n{body}")),
                truncated: self.truncated,
                total_lines,
                total_bytes: self.total_bytes,
                output_lines: line_count(&body),
                output_bytes: body.len(),
                elided_bytes,
                elided_lines,
                column_dropped_bytes: (self.column_dropped_bytes > 0)
                    .then_some(self.column_dropped_bytes),
                column_truncated_lines: (self.column_truncated_lines > 0)
                    .then_some(self.column_truncated_lines),
                artifact_id,
            };
            self.summary = Some(summary.clone());
            Ok(summary)
        }
    }
}

mod spill_flush_lifecycle {
    use maho_ai::utils::abort::AbortController;
    use maho_codemode::tool::{
        detached_cell_manager::{DetachedCellManagerOptions, EvalDetachedCellManager},
        eval_tool_options::{CreateEvalToolOptions, EvalCellInvocation, EvalKernelManager},
        image_resize::{EvalImageContent, EvalImageSdk, ImageFuture, ResizedImage},
        run_eval_cell::run_eval_cell,
        types::{
            EvalKernel, EvalKernelFuture, EvalKernelRunInput, EvalLanguage, EvalToolInput,
            KernelInterruptHandle, TimeoutBehavior,
        },
    };
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy)]
    enum Outcome {
        Complete,
        HangUntilStopped,
        Crash,
    }

    struct StubKernel {
        chunks: Vec<String>,
        outcome: Outcome,
    }

    impl EvalKernel for StubKernel {
        fn run(&self, input: EvalKernelRunInput) -> EvalKernelFuture<'_, serde_json::Value> {
            let chunks = self.chunks.clone();
            let outcome = self.outcome;
            Box::pin(async move {
                if let Some(on_started) = input.on_started {
                    on_started();
                }
                if let Some(on_message) = input.on_message {
                    for chunk in chunks {
                        on_message(&json!({"type": "text", "data": chunk}));
                    }
                }
                match outcome {
                    Outcome::Complete => Ok(json!({
                        "type": "result",
                        "ok": true,
                        "durationMs": 1.0,
                        "valueRepr": "FINAL_VALUE_MARKER"
                    })),
                    Outcome::HangUntilStopped => {
                        std::future::pending::<Result<serde_json::Value, String>>().await
                    }
                    Outcome::Crash => Err("kernel exited unexpectedly".into()),
                }
            })
        }

        fn cancel_queued<'a>(&'a self, _: &'a str, _: &'a str) -> EvalKernelFuture<'a, bool> {
            Box::pin(async { Ok(false) })
        }

        fn interrupt<'a>(
            &'a self,
            _: &'a str,
            _: Option<&'a str>,
        ) -> EvalKernelFuture<'a, KernelInterruptHandle> {
            Box::pin(async {
                Ok(KernelInterruptHandle {
                    state_retained: Box::pin(async { Ok(false) }),
                    note: None,
                })
            })
        }

        fn queue_snapshot(&self) -> (Option<String>, Vec<String>) {
            (None, Vec::new())
        }

        fn deliver_tool_reply(&self, _: serde_json::Value) -> Result<(), String> {
            Ok(())
        }

        fn reset(&self) -> EvalKernelFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn close(&self) -> EvalKernelFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    struct StubManager(Arc<StubKernel>);
    impl EvalKernelManager for StubManager {
        fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
            let kernel = self.0.clone();
            Box::pin(async move { Ok(kernel as Arc<dyn EvalKernel>) })
        }
    }

    struct StubExecutor;
    impl maho_codemode::bridges::output_bridge::OutputExecuteTool for StubExecutor {
        fn execute_tool<'a>(
            &'a self,
            _: &'a str,
            _: serde_json::Value,
            _: maho_ext_api::ExecuteToolOptions,
        ) -> maho_ext_api::ExecuteToolFuture<'a> {
            Box::pin(async { panic!("unexpected tool execution") })
        }
    }

    struct StubImages;
    impl EvalImageSdk for StubImages {
        fn resize_image<'a>(
            &'a self,
            _: Vec<u8>,
            _: &'a str,
            _: Option<usize>,
        ) -> ImageFuture<'a, Option<ResizedImage>> {
            Box::pin(async { panic!("unexpected image resize") })
        }
        fn convert_to_png<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ImageFuture<'a, Option<EvalImageContent>> {
            Box::pin(async { panic!("unexpected image conversion") })
        }
    }

    /// Generates ~72 KiB of chunks: crosses the 50 KiB spill threshold and leaves a final
    /// ~22 KiB tail strictly inside the 64 KiB BufWriter so an unflushed buffer would lose it.
    fn spilled_with_buffered_tail() -> (Vec<String>, String) {
        let mut chunks: Vec<String> = (0..800)
            .map(|i| format!("row={i:04} payload={}\n", "z".repeat(72)))
            .collect();
        chunks.push("TRAILING_BUFFERED_SENTINEL\n".into());
        let expected = chunks.concat();
        assert!(expected.len() > maho_codemode::output::streaming_output::DEFAULT_MAX_BYTES);
        (chunks, expected)
    }

    async fn read_single_artifact(dir: &std::path::Path) -> (std::path::PathBuf, String) {
        let mut entries = tokio::fs::read_dir(dir).await.expect("read artifacts dir");
        let mut paths = Vec::new();
        while let Some(entry) = entries.next_entry().await.expect("next entry") {
            paths.push(entry.path());
        }
        assert_eq!(paths.len(), 1, "expected exactly one spilled artifact file");
        let path = paths.remove(0);
        let content = tokio::fs::read_to_string(&path)
            .await
            .expect("read artifact");
        (path, content)
    }

    fn base_input() -> EvalToolInput {
        EvalToolInput {
            language: EvalLanguage::Js,
            code: "print('spill')".into(),
            summary: "spill-test".into(),
            action: None,
            timeout: None,
            on_timeout: Some(TimeoutBehavior::Error),
            reset: None,
            isolate: None,
            language_inferred: None,
        }
    }

    #[tokio::test]
    async fn run_eval_cell_flushes_spilled_artifact_on_cell_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (chunks, expected) = spilled_with_buffered_tail();
        let kernel = Arc::new(StubKernel {
            chunks,
            outcome: Outcome::Complete,
        });
        let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
        let mut options = CreateEvalToolOptions::new(
            Arc::new(StubManager(kernel)),
            Arc::new(StubExecutor),
            cells,
            Arc::new(StubImages),
        );
        options.artifacts_dir = Some(dir.path().to_path_buf());
        let controller = AbortController::new();
        let result = run_eval_cell(
            Arc::new(options),
            EvalCellInvocation {
                cell_id: "cell-end".into(),
                input: base_input(),
                signal: controller.signal(),
                steering_signal: None,
                on_update: None,
                context: None,
                model: None,
                mode: "print".into(),
                owner_session_id: None,
            },
        )
        .await
        .expect("cell should complete");

        let (artifact_path, content) = read_single_artifact(dir.path()).await;
        assert_eq!(
            result.details["meta"]["artifactId"].as_str(),
            Some(artifact_path.to_string_lossy().as_ref())
        );
        assert_eq!(content, format!("{expected}FINAL_VALUE_MARKER\n"));
    }

    #[tokio::test]
    async fn run_eval_cell_flushes_spilled_artifact_on_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (chunks, expected) = spilled_with_buffered_tail();
        let kernel = Arc::new(StubKernel {
            chunks,
            outcome: Outcome::HangUntilStopped,
        });
        let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(
            DetachedCellManagerOptions {
                run_budget_seconds: 0.15,
                hard_limit_seconds: 1.0,
                ..Default::default()
            },
        )));
        let mut options = CreateEvalToolOptions::new(
            Arc::new(StubManager(kernel)),
            Arc::new(StubExecutor),
            cells,
            Arc::new(StubImages),
        );
        options.artifacts_dir = Some(dir.path().to_path_buf());
        let controller = AbortController::new();
        let err = run_eval_cell(
            Arc::new(options),
            EvalCellInvocation {
                cell_id: "cell-timeout".into(),
                input: base_input(),
                signal: controller.signal(),
                steering_signal: None,
                on_update: None,
                context: None,
                model: None,
                mode: "print".into(),
                owner_session_id: None,
            },
        )
        .await
        .expect_err("cell should time out");
        assert!(!err.is_empty());

        let (_artifact_path, content) = read_single_artifact(dir.path()).await;
        assert_eq!(content, expected);
    }

    #[tokio::test]
    async fn run_eval_cell_flushes_spilled_artifact_on_cancel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (chunks, expected) = spilled_with_buffered_tail();
        let kernel = Arc::new(StubKernel {
            chunks,
            outcome: Outcome::HangUntilStopped,
        });
        let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
        let mut options = CreateEvalToolOptions::new(
            Arc::new(StubManager(kernel)),
            Arc::new(StubExecutor),
            cells.clone(),
            Arc::new(StubImages),
        );
        options.artifacts_dir = Some(dir.path().to_path_buf());
        let controller = AbortController::new();
        let cancel_controller = controller.clone();
        let cancel_cells = cells.clone();
        tokio::spawn(async move {
            for _ in 0..200 {
                let seen = cancel_cells
                    .lock()
                    .expect("cell manager lock")
                    .peek("cell-cancel")
                    .ok()
                    .and_then(|snap| {
                        snap.result.details["cells"][0]["output"]
                            .as_str()
                            .map(|text| text.contains("TRAILING_BUFFERED_SENTINEL"))
                    })
                    .unwrap_or(false);
                if seen {
                    cancel_controller.abort(None);
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            cancel_controller.abort(None);
        });

        let err = run_eval_cell(
            Arc::new(options),
            EvalCellInvocation {
                cell_id: "cell-cancel".into(),
                input: base_input(),
                signal: controller.signal(),
                steering_signal: None,
                on_update: None,
                context: None,
                model: None,
                mode: "print".into(),
                owner_session_id: None,
            },
        )
        .await
        .expect_err("cell should be cancelled");
        assert!(!err.is_empty());

        let (_artifact_path, content) = read_single_artifact(dir.path()).await;
        assert_eq!(content, expected);
    }

    #[tokio::test]
    async fn run_eval_cell_flushes_spilled_artifact_on_kernel_crash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (chunks, expected) = spilled_with_buffered_tail();
        let kernel = Arc::new(StubKernel {
            chunks,
            outcome: Outcome::Crash,
        });
        let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
        let mut options = CreateEvalToolOptions::new(
            Arc::new(StubManager(kernel)),
            Arc::new(StubExecutor),
            cells,
            Arc::new(StubImages),
        );
        options.artifacts_dir = Some(dir.path().to_path_buf());
        let controller = AbortController::new();
        let err = run_eval_cell(
            Arc::new(options),
            EvalCellInvocation {
                cell_id: "cell-crash".into(),
                input: base_input(),
                signal: controller.signal(),
                steering_signal: None,
                on_update: None,
                context: None,
                model: None,
                mode: "print".into(),
                owner_session_id: None,
            },
        )
        .await
        .expect_err("cell should fail on kernel crash");
        assert!(err.contains("kernel exited unexpectedly"), "got: {err}");

        let (_artifact_path, content) = read_single_artifact(dir.path()).await;
        assert_eq!(content, expected);
    }
}
