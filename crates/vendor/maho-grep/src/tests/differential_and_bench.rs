use crate::cancel::{CancelToken, Checkpoint};
use crate::identity::Identities;
use crate::matcher::{self, CheckedMatcher};
use crate::walk::{display_path, order_candidates, Candidate, Candidates};
use crate::{
    contains_nul, search_guarded, GrepError, GrepFileCount, GrepMatch, GrepMode, GrepOptions, GrepResult,
    GrepWarning,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use grep_matcher::Matcher;
use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, MmapChoice, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::types::TypesBuilder;
use ignore::{WalkBuilder, WalkState};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Preserves the pre-fix implementation inside the test module so differential
/// tests and the committed before/after benchmark run against the exact base
/// algorithm in one invocation.
mod legacy {
    use super::*;

    const SEARCH_CHUNK: usize = 256;

    #[derive(Default)]
    struct FileResult {
        rows: Vec<GrepMatch>,
        matching: u32,
        per_file_limit: bool,
        binary: bool,
        warning: Option<GrepWarning>,
    }

    struct Globs {
        include: GlobSet,
        exclude: GlobSet,
    }

    impl Globs {
        fn new(patterns: &[String]) -> Result<Self, GrepError> {
            let mut include = GlobSetBuilder::new();
            let mut exclude = GlobSetBuilder::new();
            for pattern in patterns {
                let (negative, pattern) = match pattern.strip_prefix('!') {
                    Some(pattern) => (true, pattern),
                    None => (false, pattern.as_str()),
                };
                let pattern = if pattern.contains('/') {
                    pattern.to_owned()
                } else {
                    format!("**/{pattern}")
                };
                let pattern = if pattern.ends_with('/') {
                    format!("{pattern}**")
                } else {
                    pattern
                };
                let glob = GlobBuilder::new(&pattern)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| GrepError::InvalidGlob(e.to_string()))?;
                if negative {
                    exclude.add(glob);
                } else {
                    include.add(glob);
                }
            }
            Ok(Self {
                include: include
                    .build()
                    .map_err(|e| GrepError::InvalidGlob(e.to_string()))?,
                exclude: exclude
                    .build()
                    .map_err(|e| GrepError::InvalidGlob(e.to_string()))?,
            })
        }

        fn accepts(&self, path: &Path) -> bool {
            !path.ancestors().any(|ancestor| self.exclude.is_match(ancestor))
                && (self.include.is_empty() || self.include.is_match(path))
        }
    }

    fn in_git(path: &Path) -> bool {
        path.components()
            .any(|part| part == Component::Normal(".git".as_ref()))
    }

    fn excluded_below<P: AsRef<Path>>(alias: &Path, canonical: &Path, directories: &[P]) -> Vec<PathBuf> {
        directories
            .iter()
            .filter_map(|dir| dir.as_ref().strip_prefix(canonical).ok())
            .map(|suffix| alias.join(suffix))
            .collect()
    }

    fn collect_legacy(
        options: &GrepOptions,
        cancel: &CancelToken,
        excluded_directories: &[String],
    ) -> Result<Candidates, GrepError> {
        if options.paths.is_empty() || options.paths.iter().any(|path| !Path::new(path).is_absolute()) {
            return Err(GrepError::PathNotFound(
                "paths must contain at least one absolute path".into(),
            ));
        }
        if !Path::new(&options.cwd).is_absolute() {
            return Err(GrepError::PathNotFound("cwd must be absolute".into()));
        }
        let globs = Globs::new(options.glob.as_deref().unwrap_or_default())?;
        let mut types = TypesBuilder::new();
        types.add_defaults();
        if let Some(name) = &options.r#type {
            types.select(name);
        }
        let types = types.build().map_err(|e| GrepError::UnknownType(e.to_string()))?;
        let cwd = Path::new(&options.cwd);
        let mut result = Candidates::default();
        let mut roots = HashMap::new();
        let mut existing = 0;
        let mut single_file = false;
        for root in &options.paths {
            match fs::metadata(root)
                .and_then(|metadata| fs::canonicalize(root).map(|canonical| (metadata, canonical)))
            {
                Ok((metadata, canonical)) => {
                    if excluded_directories.iter().any(|dir| canonical.starts_with(dir)) {
                        return Err(GrepError::EngineUnavailable(format!(
                            "IDENTITY_FILE_REFUSED {}",
                            canonical.display()
                        )));
                    }
                    existing += 1;
                    single_file = metadata.is_file();
                    roots.insert(Path::new(root), canonical);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => result.missing.push(root.clone()),
                Err(error) => {
                    existing += 1;
                    result.warnings.push(GrepWarning {
                        path: Some(root.clone()),
                        code: "IO_ERROR".into(),
                        message: error.to_string(),
                    });
                }
            }
        }
        if existing == 0 {
            return Err(GrepError::PathNotFound(options.paths.join(", ")));
        }
        if (options.line_start.is_some() || options.line_end.is_some())
            && (options.paths.len() != 1
                || !single_file
                || options.line_start == Some(0)
                || options.line_end == Some(0)
                || options.line_start.unwrap_or(1) > options.line_end.unwrap_or(u32::MAX))
        {
            return Err(GrepError::InvalidPattern(
                "line selectors require one file and an inclusive 1-based range".into(),
            ));
        }
        let files = Mutex::new(Vec::new());
        let warnings = Mutex::new(Vec::new());
        let gitignore = options.gitignore.unwrap_or(true);
        let excluded: Vec<PathBuf> = roots
            .iter()
            .flat_map(|(alias, canonical)| excluded_below(alias, canonical, excluded_directories))
            .collect();
        let mut builder = WalkBuilder::from_iter(roots.keys());
        builder
            .threads(std::thread::available_parallelism().map_or(1, |n| n.get()))
            .hidden(!options.hidden.unwrap_or(true))
            .git_ignore(gitignore)
            .ignore(gitignore)
            .git_global(gitignore)
            .git_exclude(gitignore)
            .require_git(false)
            .follow_links(false)
            .types(types.clone())
            .filter_entry(move |entry| {
                !in_git(entry.path()) && !excluded.iter().any(|dir| entry.path().starts_with(dir))
            });
        builder.build_parallel().run(|| {
            Box::new(|entry| {
                if cancel.check(Checkpoint::Walk).is_err() {
                    return WalkState::Quit;
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        warnings.lock().unwrap().push(GrepWarning {
                            path: None,
                            code: "WALK_ERROR".into(),
                            message: error.to_string(),
                        });
                        return WalkState::Continue;
                    }
                };
                let path = entry.path();
                if in_git(path) || !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    return WalkState::Continue;
                }
                let display = display_path(path, cwd);
                if !globs.accepts(Path::new(&display)) || types.matched(path, false).is_ignore() {
                    return WalkState::Continue;
                }
                let root = path.ancestors().nth(entry.depth()).unwrap();
                let mut canonical = roots[root].clone();
                canonical.extend(path.strip_prefix(root).unwrap().components());
                files.lock().unwrap().push(Candidate {
                    path: canonical,
                    display,
                });
                if let Some(error) = entry.error() {
                    warnings.lock().unwrap().push(GrepWarning {
                        path: Some(display_path(entry.path(), cwd)),
                        code: "WALK_ERROR".into(),
                        message: error.to_string(),
                    });
                }
                WalkState::Continue
            })
        });
        if cancel.is_aborted() {
            return Err(GrepError::Aborted);
        }
        result.warnings.extend(warnings.into_inner().unwrap());
        if !cancel.timed_out() {
            result.files = files.into_inner().unwrap();
            order_candidates(&mut result.files);
        }
        result.missing.sort();
        result.missing.dedup();
        result
            .warnings
            .sort_by(|a, b| (&a.path, &a.code, &a.message).cmp(&(&b.path, &b.code, &b.message)));
        Ok(result)
    }

    fn display_text(bytes: &[u8], max_columns: Option<u32>) -> (String, bool) {
        let bytes = match bytes.strip_suffix(b"\n") {
            Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
            None => bytes,
        };
        let text = String::from_utf8_lossy(bytes);
        if let Some(max) = max_columns {
            if let Some((boundary, _)) = text.char_indices().nth(max as usize) {
                return (format!("{}...", &text[..boundary]), true);
            }
        }
        (text.into_owned(), false)
    }

    fn in_context(line: u32, matched: &[u32], before: u32, after: u32) -> bool {
        let index = matched.partition_point(|&m| m <= line);
        (index > 0 && line - matched[index - 1] <= after)
            || (index < matched.len() && matched[index] - line <= before)
    }

    struct Collector<'a> {
        options: &'a GrepOptions,
        candidate: &'a Candidate,
        matcher: CheckedMatcher<'a>,
        rows: BTreeMap<u32, GrepMatch>,
        matched_lines: Vec<u32>,
        matching: u32,
        budget: u32,
        overflow: bool,
    }

    impl Collector<'_> {
        fn row(&self, line: u32, column: Option<u32>, bytes: &[u8], is_context: bool) -> GrepMatch {
            let (text, truncated) = display_text(bytes, self.options.max_columns);
            GrepMatch {
                path: self.candidate.display.clone(),
                line,
                column,
                text,
                is_context,
                truncated,
            }
        }

        fn context_end(&self) -> u32 {
            self.matched_lines
                .last()
                .copied()
                .unwrap_or(0)
                .saturating_add(self.options.context_after.unwrap_or(0))
        }
    }

    impl Sink for Collector<'_> {
        type Error = io::Error;

        fn matched(&mut self, searcher: &Searcher, mat: &SinkMatch<'_>) -> io::Result<bool> {
            self.matcher.cancel.check(Checkpoint::Sink)?;
            let lines: Vec<_> = mat.lines().collect();
            let mut starts = Vec::with_capacity(lines.len());
            let mut offset = mat.bytes_range_in_buffer().start;
            for bytes in &lines {
                starts.push(offset);
                offset += bytes.len();
            }
            let mut columns = vec![None; lines.len()];
            if self.options.mode() == GrepMode::Content {
                if searcher.multi_line_with_matcher(&self.matcher) {
                    self.matcher.find_iter_at(mat.buffer(), starts[0], |found| {
                        if found.start() >= offset {
                            return false;
                        }
                        let index = starts.partition_point(|&start| start <= found.start()) - 1;
                        columns[index].get_or_insert((found.start() - starts[index] + 1) as u32);
                        true
                    })?;
                } else {
                    let line = mat.bytes().strip_suffix(b"\n").unwrap_or(mat.bytes());
                    columns[0] = self.matcher.find(line)?.map(|found| (found.start() + 1) as u32);
                }
            }
            for (index, bytes) in lines.into_iter().enumerate() {
                self.matcher.cancel.check(Checkpoint::Sink)?;
                let line = mat.line_number().unwrap() as u32 + index as u32;
                if !self.options.includes_line(line) {
                    continue;
                }
                if self.matching == self.budget {
                    self.overflow = true;
                    if line > self.context_end() {
                        return Ok(false);
                    }
                    continue;
                }
                self.matching += 1;
                self.matched_lines.push(line);
                if self.options.mode() == GrepMode::Content {
                    self.rows
                        .insert(line, self.row(line, columns[index], bytes, false));
                }
                if self.options.mode() == GrepMode::Files {
                    return Ok(false);
                }
            }
            Ok(true)
        }

        fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> io::Result<bool> {
            self.matcher.cancel.check(Checkpoint::Sink)?;
            let line = context.line_number().unwrap() as u32;
            if self.overflow && line > self.context_end() {
                return Ok(false);
            }
            if self.options.mode() == GrepMode::Content
                && self.options.includes_line(line)
                && (self.matching < self.budget || line <= self.context_end())
            {
                let row = self.row(line, None, context.bytes(), true);
                self.rows.entry(line).or_insert(row);
            }
            Ok(true)
        }
    }

    fn search_file_legacy(
        candidate: &Candidate,
        options: &GrepOptions,
        regex: &RegexMatcher,
        cancel: &CancelToken,
        identities: &Identities,
    ) -> io::Result<FileResult> {
        cancel.check(Checkpoint::BeforeRead)?;
        let mut file = identities.open(&candidate.path)?;
        if contains_nul(&mut file, || cancel.check(Checkpoint::Read))? {
            return Ok(FileResult {
                binary: true,
                ..FileResult::default()
            });
        }
        cancel.check(Checkpoint::Read)?;
        file.seek(SeekFrom::Start(0))?;
        let budget = if options.mode() == GrepMode::Files {
            1
        } else {
            let per_file = options.max_count_per_file.unwrap_or(u32::MAX);
            if options.mode() == GrepMode::Content {
                per_file.min(options.max_count.map_or(u32::MAX, |max| max.saturating_add(1)))
            } else {
                per_file
            }
        };
        let mut collector = Collector {
            options,
            candidate,
            matcher: CheckedMatcher { inner: regex, cancel },
            rows: BTreeMap::new(),
            matched_lines: Vec::new(),
            matching: 0,
            budget,
            overflow: false,
        };
        let content = options.mode() == GrepMode::Content;
        SearcherBuilder::new()
            .line_number(true)
            .before_context(if content {
                options.context_before.unwrap_or(0) as usize
            } else {
                0
            })
            .after_context(if content {
                options.context_after.unwrap_or(0) as usize
            } else {
                0
            })
            .multi_line(options.multiline.unwrap_or(false))
            .binary_detection(BinaryDetection::none())
            .memory_map(MmapChoice::never())
            .bom_sniffing(false)
            .build()
            .search_reader(CheckedMatcher { inner: regex, cancel }, file, &mut collector)?;
        cancel.check(Checkpoint::Finish)?;
        collector.rows.retain(|&line, row| {
            !row.is_context
                || in_context(
                    line,
                    &collector.matched_lines,
                    options.context_before.unwrap_or(0),
                    options.context_after.unwrap_or(0),
                )
        });
        Ok(FileResult {
            rows: collector.rows.into_values().collect(),
            matching: collector.matching,
            per_file_limit: collector.overflow && options.max_count_per_file == Some(budget),
            ..FileResult::default()
        })
    }

    fn search_one_legacy(
        candidate: &Candidate,
        options: &GrepOptions,
        regex: &RegexMatcher,
        cancel: &CancelToken,
        identities: &Identities,
    ) -> io::Result<FileResult> {
        match search_file_legacy(candidate, options, regex, cancel, identities) {
            Ok(result) => Ok(result),
            Err(error) if cancel.is_aborted() || cancel.timed_out() => Err(error),
            Err(error) => Ok(FileResult {
                warning: Some(GrepWarning {
                    path: Some(candidate.display.clone()),
                    code: "IO_ERROR".into(),
                    message: error.to_string(),
                }),
                ..FileResult::default()
            }),
        }
    }

    fn committed_units(result: &GrepResult, options: &GrepOptions) -> u32 {
        if options.mode() == GrepMode::Content {
            result.counts.matches.unwrap_or(0)
        } else {
            result.counts.files
        }
    }

    fn commit_file(
        result: &mut GrepResult,
        mut file: FileResult,
        candidate: &Candidate,
        options: &GrepOptions,
    ) {
        result.skipped_binary += u32::from(file.binary);
        if let Some(warning) = file.warning {
            result.warnings.push(warning);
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

    pub fn search_guarded_legacy(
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
        let mut candidates = collect_legacy(options, cancel, excluded_directories)?;
        candidates
            .files
            .retain(|candidate| !identities.is_identity(&candidate.path));
        let mut result = GrepResult::empty(options);
        result.missing_paths = candidates.missing;
        result.warnings = candidates.warnings;
        result.timed_out = cancel.timed_out();
        let total = (!result.timed_out).then_some(candidates.files.len());
        let skipped = options.resume_after.as_ref().map_or(0, |cursor| {
            candidates
                .files
                .partition_point(|file| file.display.as_bytes() <= cursor.as_bytes())
        });
        let remaining = &candidates.files[skipped..];
        let chunk_size = match options.max_count {
            Some(cap) => (cap as usize).saturating_add(1).clamp(1, SEARCH_CHUNK),
            None => SEARCH_CHUNK,
        };
        let mut cap_prefix = None;
        let mut complete_chunk_files = 0u32;
        'chunks: for chunk in remaining.chunks(chunk_size) {
            let files: Vec<_> = chunk
                .par_iter()
                .map(|candidate| search_one_legacy(candidate, options, &regex, cancel, &identities))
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
}

fn assert_results_identical(label: &str, expected: &GrepResult, actual: &GrepResult) {
    fn file_counts(r: &GrepResult) -> Vec<(&str, Option<u32>, bool)> {
        r.file_counts
            .iter()
            .map(|f| (f.path.as_str(), f.count, f.limit_reached))
            .collect()
    }
    fn sorted_warnings(r: &GrepResult) -> Vec<(Option<&str>, &str, &str)> {
        let mut w: Vec<_> = r
            .warnings
            .iter()
            .map(|w| (w.path.as_deref(), w.code.as_str(), w.message.as_str()))
            .collect();
        w.sort();
        w
    }

    assert_eq!(actual.matches, expected.matches, "{label}: matches differ");
    assert_eq!(
        file_counts(actual),
        file_counts(expected),
        "{label}: file_counts differ"
    );
    assert_eq!(
        (actual.counts.matches, actual.counts.files, actual.counts.exact),
        (
            expected.counts.matches,
            expected.counts.files,
            expected.counts.exact
        ),
        "{label}: counts differ"
    );
    assert_eq!(
        (
            actual.files_searched,
            actual.files_total,
            &actual.resume_after,
            actual.limit_reached,
            actual.per_file_limit_reached,
            actual.skipped_binary,
            &actual.missing_paths,
            actual.timed_out,
        ),
        (
            expected.files_searched,
            expected.files_total,
            &expected.resume_after,
            expected.limit_reached,
            expected.per_file_limit_reached,
            expected.skipped_binary,
            &expected.missing_paths,
            expected.timed_out,
        ),
        "{label}: metadata differs"
    );
    assert_eq!(
        sorted_warnings(actual),
        sorted_warnings(expected),
        "{label}: warnings differ"
    );
    assert_eq!(
        actual.effective_pattern, expected.effective_pattern,
        "{label}: effective_pattern"
    );
    assert_eq!(
        actual.pattern_kind, expected.pattern_kind,
        "{label}: pattern_kind"
    );
    assert_eq!(
        actual.regex_engine, expected.regex_engine,
        "{label}: regex_engine"
    );
}

fn write_file(root: &Path, rel: &str, bytes: impl AsRef<[u8]>) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

#[test]
fn differential_matches_legacy_on_generated_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // 1. Standard, empty, nested, and multi-match text files
    write_file(root, "01_empty.txt", b"");
    write_file(
        root,
        "02_normal.rs",
        b"alpha\nneedle one\nbeta\ngamma\nneedle two\ndelta\nneedle three\nepsilon\n",
    );
    write_file(root, "sub/a/03_nested.txt", b"lead\nNEEDLE upper\ntail\n");

    // 2. NUL files: early NUL, mid NUL, and late NUL past 100 KiB after early matches
    write_file(root, "04_nul_start.bin", b"\0needle\n");
    write_file(root, "05_nul_mid.bin", b"needle\nmiddle\0after\nneedle\n");
    let mut late_nul = b"needle line 1\nneedle line 2\n".to_vec();
    late_nul.extend(std::iter::repeat_n(b'a', 100 * 1024));
    late_nul.extend_from_slice(b"\n\0\nneedle after nul\n");
    write_file(root, "06_nul_late.bin", &late_nul);

    // 3. CRLF, bare CR, no trailing newline
    write_file(root, "07_crlf.txt", b"before\r\nneedle crlf\r\nafter\r\n");
    write_file(root, "08_bare_cr.txt", b"needle\r");
    write_file(root, "09_no_nl.txt", b"line1\nneedle no newline");

    // 4. Invalid UTF-8 (still text, not binary)
    write_file(
        root,
        "10_invalid_utf8.txt",
        b"\x80\xff before\n\xe9 needle \xfe\xff\n\xc3\x28 after\n",
    );

    // 5. Very long line (> 150 KiB single line)
    let mut long_line = vec![b'x'; 75 * 1024];
    long_line.extend_from_slice(b"needle_mid");
    long_line.extend(std::iter::repeat_n(b'y', 75 * 1024));
    long_line.extend_from_slice(b"needle_end\nsecond line needle\n");
    write_file(root, "11_very_long.txt", &long_line);

    // 6. UTF-16 LE BOM, UTF-16 BE BOM (contain NUL bytes), and UTF-8 BOM
    let mut utf16le = vec![0xFF, 0xFE];
    for ch in "needle\n".encode_utf16() {
        utf16le.extend_from_slice(&ch.to_le_bytes());
    }
    write_file(root, "12_utf16le.txt", &utf16le);

    let mut utf16be = vec![0xFE, 0xFF];
    for ch in "needle\n".encode_utf16() {
        utf16be.extend_from_slice(&ch.to_be_bytes());
    }
    write_file(root, "13_utf16be.txt", &utf16be);

    write_file(root, "14_utf8bom.txt", b"\xEF\xBB\xBFneedle with bom\n");

    // 7. .gitignore, hidden files, and .git directory
    write_file(root, ".gitignore", b"*.ignored\n!kept.ignored\nignored_dir/\n");
    write_file(root, "15_skip.ignored", b"needle ignored\n");
    write_file(root, "kept.ignored", b"needle kept by negation\n");
    write_file(root, "ignored_dir/inside.txt", b"needle in ignored dir\n");
    write_file(root, ".hidden_file", b"needle in hidden file\n");
    write_file(root, ".git/config", b"needle inside dot git\n");

    // 8. Symlinks (file link, dir link, broken link)
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("02_normal.rs"), root.join("16_link_file.rs")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("17_link_dir")).unwrap();
        std::os::unix::fs::symlink(root.join("does_not_exist"), root.join("18_broken_link.txt")).unwrap();
    }

    // 9. Permission-denied file and directory (Unix non-root)
    #[cfg(unix)]
    let perm_paths = {
        use std::os::unix::fs::PermissionsExt;
        write_file(root, "19_unreadable.txt", b"needle secret\n");
        write_file(root, "20_unreadable_dir/file.txt", b"needle secret dir\n");
        let f = root.join("19_unreadable.txt");
        let d = root.join("20_unreadable_dir");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o000)).unwrap();
        (f, d)
    };

    // 10. Extra padding files to cross chunk boundaries
    for i in 0..320 {
        let body = if i % 50 == 0 {
            format!("line 1\nneedle hit {i}\nline 3\n")
        } else {
            format!("ordinary file {i}\n")
        };
        write_file(root, &format!("pad/p_{i:03}.txt"), body);
    }

    let root_str = root.to_str().unwrap().to_owned();
    let base_opts = GrepOptions {
        pattern: "needle".into(),
        paths: vec![root_str.clone()],
        cwd: root_str.clone(),
        ..GrepOptions::default()
    };

    let cases: Vec<(&str, GrepOptions)> = vec![
        ("default_content", base_opts.clone()),
        (
            "content_context_and_columns",
            GrepOptions {
                context_before: Some(2),
                context_after: Some(2),
                max_columns: Some(40),
                ..base_opts.clone()
            },
        ),
        (
            "content_global_limit_3",
            GrepOptions {
                max_count: Some(3),
                context_before: Some(1),
                context_after: Some(1),
                ..base_opts.clone()
            },
        ),
        (
            "content_per_file_limit_1",
            GrepOptions {
                max_count_per_file: Some(1),
                context_before: Some(1),
                context_after: Some(1),
                ..base_opts.clone()
            },
        ),
        (
            "count_mode_capped",
            GrepOptions {
                mode: Some(GrepMode::Count),
                max_count: Some(4),
                max_count_per_file: Some(2),
                ..base_opts.clone()
            },
        ),
        (
            "files_mode_uncapped",
            GrepOptions {
                mode: Some(GrepMode::Files),
                ..base_opts.clone()
            },
        ),
        (
            "files_mode_capped_2",
            GrepOptions {
                mode: Some(GrepMode::Files),
                max_count: Some(2),
                ..base_opts.clone()
            },
        ),
        (
            "ignore_case_and_no_gitignore",
            GrepOptions {
                ignore_case: Some(true),
                gitignore: Some(false),
                hidden: Some(false),
                ..base_opts.clone()
            },
        ),
        (
            "multiline_mode",
            GrepOptions {
                pattern: "before\\r?\\nneedle".into(),
                multiline: Some(true),
                ..base_opts.clone()
            },
        ),
        (
            "literal_mode",
            GrepOptions {
                pattern: "needle".into(),
                literal: Some(true),
                ..base_opts.clone()
            },
        ),
        (
            "resume_after_mid",
            GrepOptions {
                resume_after: Some("10_invalid_utf8.txt".into()),
                max_count: Some(5),
                ..base_opts.clone()
            },
        ),
        (
            "missing_and_overlapping_roots",
            GrepOptions {
                paths: vec![
                    root.join("sub").to_str().unwrap().to_owned(),
                    root_str.clone(),
                    root.join("nonexistent_path.rs").to_str().unwrap().to_owned(),
                ],
                ..base_opts.clone()
            },
        ),
    ];

    for (label, opts) in &cases {
        let cancel_old = CancelToken::new(None);
        let cancel_new = CancelToken::new(None);
        let expected = legacy::search_guarded_legacy(opts, &cancel_old, &[], &[]).unwrap();
        let actual = search_guarded(opts, &cancel_new, &[], &[]).unwrap();
        assert_results_identical(label, &expected, &actual);
    }

    // Explicitly verify late-NUL file is skipped as binary even with max_count_per_file=1 and Files mode
    for mode in [GrepMode::Content, GrepMode::Count, GrepMode::Files] {
        let opts = GrepOptions {
            pattern: "needle".into(),
            paths: vec![root.join("06_nul_late.bin").to_str().unwrap().to_owned()],
            cwd: root_str.clone(),
            mode: Some(mode),
            max_count_per_file: Some(1),
            max_count: Some(1),
            ..GrepOptions::default()
        };
        let expected = legacy::search_guarded_legacy(&opts, &CancelToken::new(None), &[], &[]).unwrap();
        let actual = search_guarded(&opts, &CancelToken::new(None), &[], &[]).unwrap();
        assert_results_identical(&format!("late_nul_{mode:?}"), &expected, &actual);
        assert_eq!(actual.skipped_binary, 1);
        assert!(actual.matches.is_empty());
        assert!(actual.file_counts.is_empty());
    }

    // Restore permissions so tempdir cleanup succeeds cleanly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&perm_paths.0, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&perm_paths.1, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn abort_in_the_middle_returns_aborted_at_every_phase() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..30 {
        write_file(
            dir.path(),
            &format!("f_{i:02}.txt"),
            format!("{}needle\n", "no match line\n".repeat(4_000)),
        );
    }
    let root_str = dir.path().to_str().unwrap().to_owned();
    let opts = GrepOptions {
        pattern: "needle".into(),
        paths: vec![root_str.clone()],
        cwd: root_str,
        ..GrepOptions::default()
    };

    for phase in [
        Checkpoint::Walk,
        Checkpoint::BeforeRead,
        Checkpoint::Read,
        Checkpoint::Scan,
        Checkpoint::Sink,
    ] {
        let start = Instant::now();
        let aborted = Arc::new(AtomicBool::new(false));
        let mark = aborted.clone();
        let hits = AtomicUsize::new(0);
        let mut cancel = CancelToken::with_clock(start + Duration::from_secs(30), move |point| {
            if point == phase && hits.fetch_add(1, Ordering::Relaxed) >= 2 {
                mark.store(true, Ordering::Release);
            }
            start
        });
        cancel.aborted = aborted;
        let res = search_guarded(&opts, &cancel, &[], &[]);
        assert!(
            matches!(res, Err(GrepError::Aborted)),
            "expected Aborted at phase {phase:?}, got {res:?}"
        );
    }
}

#[test]
fn bench_before_and_after_in_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file_count = 2_000usize;
    for i in 0..file_count {
        let content = if i == file_count - 1 {
            "pub fn target() {}\n// RARE_BENCH_NEEDLE\n".to_owned()
        } else {
            format!("pub fn func_{i:04}() -> usize {{ {i} }}\n")
        };
        write_file(root, &format!("pkg_{:02}/mod_{:04}.rs", i / 100, i), content);
    }
    let root_str = root.to_str().unwrap().to_owned();

    let rare_opts = GrepOptions {
        pattern: "RARE_BENCH_NEEDLE".into(),
        paths: vec![root_str.clone()],
        cwd: root_str.clone(),
        max_count: Some(100),
        ..GrepOptions::default()
    };
    let common_opts = GrepOptions {
        pattern: "pub fn".into(),
        paths: vec![root_str.clone()],
        cwd: root_str,
        max_count: Some(100),
        ..GrepOptions::default()
    };

    for (name, opts) in [("rare_2k", &rare_opts), ("common_2k", &common_opts)] {
        let t0 = Instant::now();
        let old = legacy::search_guarded_legacy(opts, &CancelToken::new(None), &[], &[]).unwrap();
        let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let new = search_guarded(opts, &CancelToken::new(None), &[], &[]).unwrap();
        let new_ms = t1.elapsed().as_secs_f64() * 1000.0;

        assert_results_identical(name, &old, &new);
        eprintln!(
            "BENCH {name}: legacy={old_ms:.2}ms new={new_ms:.2}ms speedup={:.2}x",
            old_ms / new_ms.max(0.001)
        );
    }
}
