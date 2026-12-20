use crate::grep::engine::*;
pub fn walker_flags(request: &GrepEngineRequest) -> Vec<String> {
    let mut args = Vec::new();
    if request.hidden.unwrap_or(true) {
        args.push("--hidden".into());
    }
    args.push(
        if request.gitignore.unwrap_or(true) {
            "--no-require-git"
        } else {
            "--no-ignore"
        }
        .into(),
    );
    if let Some(globs) = &request.glob {
        for negated in [false, true] {
            for glob in globs.iter().filter(|g| g.starts_with('!') == negated) {
                args.extend(["-g".into(), glob.clone()]);
            }
        }
    }
    if let Some(kind) = &request.r#type {
        args.extend(["--type".into(), kind.clone()]);
    }
    if request.hidden.unwrap_or(true) {
        args.extend(["-g".into(), "!.git".into()]);
    }
    args
}
pub fn matcher_flags(request: &GrepEngineRequest) -> Vec<String> {
    let mut args = [
        "--json",
        "--line-number",
        "--color=never",
        "--encoding",
        "none",
    ]
    .map(str::to_owned)
    .to_vec();
    for (enabled, flag) in [
        (request.ignore_case, "-i"),
        (request.literal, "-F"),
        (request.multiline, "-U"),
        (request.pcre2, "--pcre2"),
    ] {
        if enabled == Some(true) {
            args.push(flag.into());
        }
    }
    for (value, flag) in [
        (request.context_before, "-B"),
        (request.context_after, "-A"),
    ] {
        if let Some(value) = value {
            args.extend([flag.into(), value.to_string()]);
        }
    }
    if request.mode == Some(GrepMode::Files) {
        args.extend(["-m".into(), "1".into()]);
    } else if request.mode.unwrap_or(GrepMode::Content) == GrepMode::Content
        && request.line_start.is_none()
        && request.line_end.is_none()
        && let Some(cap) = request.max_count_per_file
    {
        args.extend(["-m".into(), cap.saturating_add(1).to_string()]);
    }
    args
}

pub fn argument_cost(candidate: &super::enumerate::Candidate, platform: &str) -> usize {
    super::argv::argv_cost(&candidate.absolute.to_string_lossy(), platform)
}

/// The argument list a launch over `segment` is planned against, each candidate named as an explicit path: rg searches
/// a named file as-is (no walk, ignore, glob, type or size filter), so enumeration stays the only filter and no launch
/// re-walks a root (senpi#8024). A launch itself carries the fixed part of this list and names every file by the
/// descriptor it reads instead (`pinned_files`).
pub fn segment_flags(
    segment: &[&super::enumerate::Candidate],
    pattern: &str,
    walk: &[String],
    matcher: &[String],
) -> Vec<String> {
    let mut args = matcher.to_vec();
    // A memory map would make a large file's resident size grow to the whole file; the read buffer keeps it bounded.
    args.extend(["--sort".into(), "path".into(), "--no-mmap".into()]);
    args.extend(walk.iter().cloned());
    args.extend(["--".into(), pattern.into()]);
    args.extend(
        segment
            .iter()
            .map(|candidate| candidate.absolute.to_string_lossy().into_owned()),
    );
    args
}
