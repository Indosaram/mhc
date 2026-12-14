//! Post-edit LSP diagnostics: after `write`/`edit`/`apply_patch`, report errors in the touched files.
use crate::hooks::{HookFuture, Mutation, PostMutationHook};
use crate::limits::DIAGNOSTICS_CONCURRENCY;
use crate::tools::{LspTools, ToolOutput};
use futures::stream::{self, StreamExt};
use serde_json::Value;
use std::collections::BTreeSet;

pub const MUTATION_TOOLS: [&str; 3] = ["write", "edit", "apply_patch"];
const CLEAN: &str = "No diagnostics found";

fn add(paths: &mut Vec<String>, seen: &mut BTreeSet<String>, value: Option<&Value>) {
    if let Some(path) = value
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        && seen.insert(path.to_owned())
    {
        paths.push(path.to_owned());
    }
}

/// Paths a mutation tool call touched, from its input (`path`, `filePath`, `paths`, `filePaths`,
/// patch headers in `input`, and `files`/`changes` entries).
pub fn extract_mutated_file_paths(input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    let mut seen = BTreeSet::new();
    add(&mut paths, &mut seen, input.get("path"));
    add(&mut paths, &mut seen, input.get("filePath"));
    for key in ["paths", "filePaths"] {
        for item in input
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            add(&mut paths, &mut seen, Some(item));
        }
    }
    if let Some(patch) = input.get("input").and_then(Value::as_str) {
        for line in patch.split('\n') {
            let header = ["*** Add File: ", "*** Update File: ", "*** Move to: "]
                .iter()
                .find_map(|prefix| line.strip_prefix(prefix));
            if let Some(path) = header {
                let value = Value::String(path.trim().to_owned());
                add(&mut paths, &mut seen, Some(&value));
            }
        }
    }
    for key in ["files", "changes"] {
        for item in input
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            for field in ["path", "filePath", "movePath"] {
                add(&mut paths, &mut seen, item.get(field));
            }
        }
    }
    paths
}

/// Whether a diagnostics result needs no attention: nothing was found, or no language server could
/// answer (none configured for the extension, not installed, or unable to start), which says
/// nothing about the file.
pub fn is_clean(output: &ToolOutput) -> bool {
    output.details["errorKind"] == "missing_dependency" || matches!(output.text.trim(), "" | CLEAN)
}

/// Appended block for one file with errors.
pub fn error_block(file: &str, report: &str) -> String {
    format!("\n\nLSP errors detected in {file}, please fix:\n{report}")
}

/// [`PostMutationHook`] running `lsp_diagnostics` (errors only) on each mutated file.
pub struct LspDiagnosticsHook {
    pub tools: LspTools,
}

impl PostMutationHook for LspDiagnosticsHook {
    fn id(&self) -> &str {
        "lsp-diagnostics"
    }

    fn after_mutation<'a>(&'a self, mutation: &'a Mutation) -> HookFuture<'a, Option<String>> {
        Box::pin(async move {
            if !MUTATION_TOOLS.contains(&mutation.tool_name.as_str()) {
                return None;
            }
            // PERF-DIVERGENCE(pi-lsp-client src/lsp/post-edit-diagnostics.ts): checks one file at
            // a time; this port keeps up to DIAGNOSTICS_CONCURRENCY files in flight and appends
            // the blocks in file order.
            // Indexed rather than borrowed items: a closure over `&String` is not general enough
            // over lifetimes for the `Send` bound of the boxed hook future.
            let reports: Vec<_> = stream::iter(0..mutation.files.len())
                .map(move |index| async move {
                    let file = &mutation.files[index];
                    let report = self
                        .tools
                        .diagnostics(&mutation.cwd, file, Some("error"))
                        .await;
                    (file, report)
                })
                .buffered(DIAGNOSTICS_CONCURRENCY)
                .collect()
                .await;
            let mut blocks = String::new();
            for (file, report) in reports {
                let Ok(output) = report else {
                    continue;
                };
                if !is_clean(&output) {
                    blocks.push_str(&error_block(file, output.text.trim()));
                }
            }
            (!blocks.is_empty()).then_some(blocks)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigPaths;
    use crate::manager::LspManager;
    use serde_json::json;

    #[test]
    fn mutated_paths_from_all_input_shapes() {
        let input = json!({
            "path": "a.ts", "filePath": "a.ts", "paths": ["b.ts", 3], "filePaths": ["c.ts"],
            "input": "*** Begin Patch\n*** Add File: d.ts\n*** Update File: e.ts\n*** Move to: f.ts\n*** Delete File: g.ts\n",
            "files": [{"path": "h.ts", "movePath": "i.ts"}], "changes": [{"filePath": "j.ts"}]
        });
        assert_eq!(
            extract_mutated_file_paths(&input),
            [
                "a.ts", "b.ts", "c.ts", "d.ts", "e.ts", "f.ts", "h.ts", "i.ts", "j.ts"
            ]
        );
    }

    fn output(text: &str, details: Value) -> ToolOutput {
        ToolOutput {
            text: text.to_owned(),
            details,
        }
    }

    #[test]
    fn clean_reports() {
        assert!(is_clean(&output("", json!({}))));
        assert!(is_clean(&output("No diagnostics found", json!({}))));
        assert!(!is_clean(&output("error at 1:0: bad", json!({}))));
        assert_eq!(
            error_block("a.ts", "x"),
            "\n\nLSP errors detected in a.ts, please fix:\nx"
        );
    }

    #[test]
    fn a_missing_server_is_clean_whatever_its_message_says() {
        let missing = json!({"errorKind": "missing_dependency"});
        for text in [
            "No LSP server configured for extension: .md\n...",
            "LSP server 'bash' is configured but NOT INSTALLED.\n...",
            "rust-analyzer exited while loading Rust standard library sources.\n...",
        ] {
            assert!(is_clean(&output(text, missing.clone())), "{text}");
        }
    }

    #[tokio::test]
    async fn a_configured_server_that_is_not_installed_adds_nothing_to_an_edit() {
        // Given a user config that names a server for `.mhcq` whose command exists nowhere.
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("lsp-client.json");
        std::fs::write(
            &config,
            json!({"lsp": {"absent": {"command": ["mhc-test-absent-lsp"], "extensions": [".mhcq"]}}})
                .to_string(),
        )
        .expect("config");
        std::fs::write(dir.path().join("a.mhcq"), "x").expect("source");
        let hook = LspDiagnosticsHook {
            tools: LspTools::new(
                LspManager::new(Default::default()),
                ConfigPaths {
                    project: Vec::new(),
                    user: vec![config],
                    trusted_project: None,
                },
            ),
        };
        // When the diagnostics of that file are asked for, the server is reported missing.
        let result = hook
            .tools
            .diagnostics(dir.path(), "a.mhcq", Some("error"))
            .await
            .expect("a missing server is a result");
        assert_eq!(result.details["errorKind"], "missing_dependency");
        assert!(result.text.contains("NOT INSTALLED"), "{}", result.text);
        // Then the post-edit hook appends no `LSP errors detected` block for it.
        let mutation = Mutation {
            tool_name: "write".into(),
            tool_call_id: "1".into(),
            cwd: dir.path().to_path_buf(),
            files: vec!["a.mhcq".into()],
        };
        assert_eq!(hook.after_mutation(&mutation).await, None);
    }
}
