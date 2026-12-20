use crate::{
    definition::AbortSignal,
    grep::{engine::*, rg::paths::path_order},
};
use std::time::{Duration, Instant};

/// senpi `RgEngineOptions`; the process and clock seams are the native `run`/`Instant`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RgEngineOptions {
    /// Batches per-file arguments under this many command-line characters instead of the platform budget.
    pub batch_budget: Option<usize>,
}

/// A recursive rg walk per ordered segment, never a second implementation of ignore rules.
pub async fn search(
    request: GrepEngineRequest,
    signal: &AbortSignal,
) -> Result<GrepEngineResult, GrepEngineError> {
    search_with_options(request, signal, RgEngineOptions::default()).await
}

pub async fn search_with_options(
    request: GrepEngineRequest,
    signal: &AbortSignal,
    options: RgEngineOptions,
) -> Result<GrepEngineResult, GrepEngineError> {
    let started = Instant::now();
    let timeout = request.timeout_ms.unwrap_or(30000);
    let deadline = started + Duration::from_millis(u64::from(timeout));
    let mut result = GrepEngineResult {
        matches: Vec::new(),
        file_counts: Vec::new(),
        counts: maho_grep::GrepCounts {
            matches: if request.mode == Some(GrepMode::Files) {
                None
            } else {
                Some(0)
            },
            files: 0,
            exact: true,
        },
        files_searched: 0,
        files_total: None,
        resume_after: None,
        limit_reached: false,
        per_file_limit_reached: false,
        skipped_binary: 0,
        missing_paths: Vec::new(),
        warnings: Vec::new(),
        timed_out: false,
        elapsed_ms: 0.0,
        effective_pattern: request.pattern.clone(),
        pattern_kind: if request.literal == Some(true) {
            "literal"
        } else {
            "regex"
        }
        .into(),
        regex_engine: if request.pcre2 == Some(true) {
            "pcre2"
        } else {
            "rust"
        }
        .into(),
    };
    let platform = super::rg::argv::platform();
    if let Some(overflow) =
        super::rg::argv::command_line_overflow(std::slice::from_ref(&request.pattern), platform)
    {
        return Err(GrepEngineError::InvalidPattern(format!(
            "Pattern is too long to pass to ripgrep: {overflow}. Shorten it."
        )));
    }
    let mut ordered: Option<Vec<super::rg::enumerate::Candidate>> = None;
    let mut skipped = 0u32;
    let work = async {
        super::rg::process::check(deadline, signal)?;
        let roots = super::rg::enumerate::resolve_roots(&request, &mut result).await?;
        super::rg::process::check(deadline, signal)?;
        let guard = std::sync::Arc::new(super::roots::IdentityGuard::load().await?);
        let walk = super::rg::args::walker_flags(&request);
        let matcher = super::rg::args::matcher_flags(&request);
        let walked = ordered.insert(
            super::rg::enumerate::enumerate_candidates(
                &roots,
                std::path::Path::new(&request.cwd),
                &walk,
                &mut result,
                deadline,
                signal,
                &guard,
            )
            .await?,
        );
        // Identities are dropped while the candidates are collected (senpi#7528): before the ordinals, the binary scan
        // and the search name any file. rg reads no file by name: the binary scan and the search each open a candidate
        // through `guard` first, so a link to an identity swapped in after the listing is refused there. The `--files`
        // listing still walks identity directories, reading directory entries and ignore files but no file contents.
        let candidates: Vec<_> = match &request.resume_after {
            None => walked.clone(),
            Some(cursor) => walked
                .iter()
                .filter(|candidate| path_order(&candidate.display, cursor).is_gt())
                .cloned()
                .collect(),
        };
        // Ordinals stay global, so the walk position and counts cover the prefix an earlier call already searched.
        skipped = u32::try_from(walked.len() - candidates.len()).unwrap_or(u32::MAX);
        result.files_searched = skipped;
        result.skipped_binary = u32::try_from(
            candidates
                .iter()
                .filter(|candidate| candidate.binary)
                .count(),
        )
        .unwrap_or(u32::MAX);
        super::rg::segments::search_segments(
            &candidates,
            &request,
            &walk,
            &matcher,
            &mut result,
            options.batch_budget,
            deadline,
            signal,
            &guard,
        )
        .await
    }
    .await;
    match work {
        Err(GrepEngineError::EngineUnavailable(message)) if message == "TIMED_OUT" => {
            result.timed_out = true;
            result.warnings.push(maho_grep::GrepWarning {
                path: None,
                code: "TIMED_OUT".into(),
                message: format!(
                    "Timed out after {timeout} ms; showing the completed ordered prefix."
                ),
            });
        }
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    result.files_total = ordered
        .as_ref()
        .map(|walked| u32::try_from(walked.len()).unwrap_or(u32::MAX));
    if result
        .files_total
        .is_none_or(|total| result.files_searched < total)
    {
        result.resume_after = match &ordered {
            Some(walked) if result.files_searched > skipped => {
                Some(walked[result.files_searched as usize - 1].display.clone())
            }
            _ => request.resume_after.clone(),
        };
    }
    result.counts.exact =
        !result.limit_reached && !result.per_file_limit_reached && !result.timed_out;
    result.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(result)
}
