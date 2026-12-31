use super::read::{search_one, FileResult, WorkerState};
use super::sink::in_context;
use crate::cancel::CancelToken;
use crate::identity::Identities;
use crate::matcher;
use crate::walk::{self, Candidate};
use crate::{GrepError, GrepFileCount, GrepMode, GrepOptions, GrepResult, GrepWarning};
use rayon::prelude::*;
use std::time::Instant;

const SEARCH_CHUNK: usize = 256;
const MAX_SEARCH_CHUNK: usize = 16_384;

fn committed_units(result: &GrepResult, options: &GrepOptions) -> u32 {
    if options.mode() == GrepMode::Content {
        result.counts.matches.unwrap_or(0)
    } else {
        result.counts.files
    }
}

fn commit_file(result: &mut GrepResult, mut file: FileResult, candidate: &Candidate, options: &GrepOptions) {
    result.skipped_binary += u32::from(file.binary);
    if let Some(warning) = file.warning {
        result.warnings.push(*warning);
    }
    result.per_file_limit_reached |= file.per_file_limit;
    if file.matching == 0 {
        return;
    }
    let content = options.mode() == GrepMode::Content;
    let used = if content {
        result.counts.matches.unwrap()
    } else {
        result.counts.files
    };
    let remaining = options.max_count.map_or(u32::MAX, |cap| cap.saturating_sub(used));
    let units = if content { file.matching } else { 1 };
    // The extra row/file proves overflow. Equality alone proves nothing.
    result.limit_reached = units > remaining;
    if remaining == 0 {
        return;
    }
    if content {
        let admitted = file.matching.min(remaining);
        let lines: Vec<_> = file
            .rows
            .iter()
            .filter(|row| !row.is_context)
            .take(admitted as usize)
            .map(|row| row.line)
            .collect();
        file.rows.retain(|row| {
            if row.is_context {
                in_context(
                    row.line,
                    &lines,
                    options.context_before.unwrap_or(0),
                    options.context_after.unwrap_or(0),
                )
            } else {
                lines.binary_search(&row.line).is_ok()
            }
        });
        result.matches.extend(file.rows);
        *result.counts.matches.as_mut().unwrap() += admitted;
    } else {
        let count = (options.mode() == GrepMode::Count).then_some(file.matching);
        result.file_counts.push(GrepFileCount {
            path: candidate.display.clone(),
            count,
            limit_reached: file.per_file_limit,
        });
        if let Some(total) = &mut result.counts.matches {
            *total += file.matching;
        }
    }
    result.counts.files += 1;
}

/// Synchronous Rust core. The N-API task runs this on its libuv worker; only
/// ignore and rayon create search workers. Results cross the commit boundary
/// in path order, never in worker completion order.
pub fn search(options: &GrepOptions, cancel: &CancelToken) -> Result<GrepResult, GrepError> {
    search_guarded(options, cancel, &[], &[])
}

/// [`search`] that never walks into `excluded_directories` and never reads one of `identities` (senpi#7528).
pub fn search_guarded(
    options: &GrepOptions,
    cancel: &CancelToken,
    identities: &[String],
    excluded_directories: &[String],
) -> Result<GrepResult, GrepError> {
    let start = Instant::now();
    if cancel.is_aborted() {
        return Err(GrepError::Aborted);
    }
    let regex = matcher::compile(options)?;
    let identities = Identities::new(identities);
    let mut candidates = walk::collect(options, cancel, excluded_directories)?;
    candidates
        .files
        .retain(|candidate| !identities.is_identity(&candidate.path));
    let mut result = GrepResult::empty(options);
    result.missing_paths = candidates.missing;
    result.warnings = candidates.warnings;
    result.timed_out = cancel.timed_out();
    // A timed-out walk returns no candidates, so its total is unknown.
    let total = (!result.timed_out).then_some(candidates.files.len());
    let skipped = options.resume_after.as_ref().map_or(0, |cursor| {
        candidates
            .files
            .partition_point(|file| file.display.as_bytes() <= cursor.as_bytes())
    });
    let remaining = &candidates.files[skipped..];
    let min_chunk = match options.max_count {
        Some(cap) => (cap as usize).saturating_add(1).clamp(1, SEARCH_CHUNK),
        None => MAX_SEARCH_CHUNK,
    };
    let mut chunk_size = min_chunk;
    let mut offset = 0usize;
    let mut cap_prefix = None;
    let mut complete_chunk_files = 0u32;
    'chunks: while offset < remaining.len() {
        let end = offset.saturating_add(chunk_size).min(remaining.len());
        let chunk = &remaining[offset..end];
        offset = end;
        #[cfg(test)]
        crate::test_stats::CHUNK_BARRIERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let units_before = committed_units(&result, options);
        let files: Vec<_> = chunk
            .par_iter()
            .map_init(
                || WorkerState::new(options),
                |worker, candidate| search_one(candidate, options, &regex, cancel, &identities, worker),
            )
            .collect();
        let mut committed = 0u32;
        for (candidate, file) in chunk.iter().zip(files) {
            match file {
                Ok(file) => {
                    commit_file(&mut result, file, candidate, options);
                    committed += 1;
                    if cap_prefix.is_none()
                        && options
                            .max_count
                            .is_some_and(|cap| committed_units(&result, options) >= cap)
                    {
                        cap_prefix = Some(complete_chunk_files + committed);
                    }
                }
                Err(_) if cancel.is_aborted() => return Err(GrepError::Aborted),
                Err(_) if cancel.timed_out() => {
                    result.timed_out = true;
                    // Files committed before this one form a complete ordered prefix.
                    complete_chunk_files += committed;
                    break 'chunks;
                }
                Err(error) => return Err(GrepError::EngineUnavailable(error.to_string())),
            }
            if result.limit_reached {
                break 'chunks;
            }
        }
        complete_chunk_files += committed;
        if let Some(cap) = options.max_count {
            let units_after = committed_units(&result, options);
            let chunk_units = units_after.saturating_sub(units_before) as usize;
            if chunk_units == 0 {
                chunk_size = chunk_size.saturating_mul(4).clamp(min_chunk, MAX_SEARCH_CHUNK);
            } else {
                let remaining_units = (cap.saturating_sub(units_after) as usize).saturating_add(1);
                let estimated = chunk.len().saturating_mul(remaining_units).div_ceil(chunk_units);
                chunk_size = estimated.clamp(min_chunk, MAX_SEARCH_CHUNK);
            }
        }
    }
    let searched = if result.timed_out {
        complete_chunk_files
    } else if result.limit_reached {
        cap_prefix.unwrap_or(complete_chunk_files)
    } else {
        remaining.len() as u32
    };
    result.files_searched = skipped as u32 + searched;
    result.files_total = total.map(|total| total as u32);
    if total != Some(result.files_searched as usize) {
        result.resume_after = if searched > 0 {
            Some(
                candidates.files[result.files_searched as usize - 1]
                    .display
                    .clone(),
            )
        } else {
            options.resume_after.clone()
        };
    }
    if cancel.is_aborted() {
        return Err(GrepError::Aborted);
    }
    if result.timed_out {
        result.warnings.push(GrepWarning {
            path: None,
            code: "TIMEOUT".into(),
            message: "Search timed out; returning the completed ordered prefix".into(),
        });
    }
    result.counts.exact = !(result.limit_reached || result.per_file_limit_reached || result.timed_out);
    result.elapsed_ms = start.elapsed().as_millis() as f64;
    Ok(result)
}
