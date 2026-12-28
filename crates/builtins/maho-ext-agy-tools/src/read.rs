//! `read_file` for text: agy's line window, byte window and headers.

pub const MAX_LINES: usize = 800;
pub const MAX_BYTES: usize = 46_080;

pub fn read_text(
    content: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    byte_offset: usize,
) -> Result<String, String> {
    if content.is_empty() {
        return Ok("File is empty".into());
    }
    if let (Some(start), Some(end)) = (start_line, end_line)
        && start > end
    {
        return Err(format!(
            "invalid line range: StartLine {start} is greater than EndLine {end}"
        ));
    }
    if start_line == Some(0) {
        return Err("invalid StartLine 0: must be at least 1".into());
    }
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let total = lines.len();
    // A start past the end shows the last line.
    let start = start_line.unwrap_or(1).min(total);
    let end = end_line
        .unwrap_or(total)
        .clamp(start, total)
        .min(start + MAX_LINES - 1);
    let range = lines[start - 1..end].concat();
    let range = range.strip_suffix('\n').unwrap_or(&range);
    if byte_offset == 0 && range.len() <= MAX_BYTES {
        return Ok(format!("Showing lines {start}-{end} of {total}\n{range}"));
    }
    let size = range.len();
    if byte_offset > size {
        return Err(format!(
            "invalid ByteOffset: offset {byte_offset} is beyond the content length ({size} bytes) of lines {start}-{end}"
        ));
    }
    let from = floor_boundary(range, byte_offset);
    let to = floor_boundary(range, (from + MAX_BYTES).min(size));
    let header = format!(
        "Partial read (lines {start}-{end} of {total}). Showing bytes {from}-{to} of {size} in this line range"
    );
    let header = if to < size {
        format!(
            "{header}, truncated at the {MAX_BYTES}-byte limit. To read the rest of this line range, call this tool again with the same StartLine and EndLine and ByteOffset={to}."
        )
    } else {
        format!("{header}.")
    };
    Ok(format!("{header}\n{}", &range[from..to]))
}

fn floor_boundary(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_is_capped_at_the_line_window() {
        let content = "x\n".repeat(1041);
        let text = read_text(&content, None, None, 0).expect("read");
        assert_eq!(text.lines().next(), Some("Showing lines 1-800 of 1041"));
        assert_eq!(text.lines().count(), 801);
    }

    #[test]
    fn a_large_range_continues_from_the_byte_offset() {
        let content = format!("{}\n", "y".repeat(49_814));
        let first = read_text(&content, Some(1), Some(1), 0).expect("first");
        assert!(first.starts_with("Partial read (lines 1-1 of 1). Showing bytes 0-46080 of 49814 in this line range, truncated at the 46080-byte limit. To read the rest of this line range, call this tool again with the same StartLine and EndLine and ByteOffset=46080.\n"));
        let rest = read_text(&content, Some(1), Some(1), 46_080).expect("rest");
        assert!(rest.starts_with(
            "Partial read (lines 1-1 of 1). Showing bytes 46080-49814 of 49814 in this line range.\n"
        ));
    }

    #[test]
    fn empty_files_and_reversed_ranges_use_agy_wording() {
        assert_eq!(read_text("", None, None, 0).as_deref(), Ok("File is empty"));
        assert_eq!(
            read_text("a\n", Some(9), Some(3), 0),
            Err("invalid line range: StartLine 9 is greater than EndLine 3".into())
        );
        let past = |start, end, offset| read_text("a\nb\nc\n", start, end, offset);
        assert_eq!(
            past(Some(9), None, 0).as_deref(),
            Ok("Showing lines 3-3 of 3\nc")
        );
        assert_eq!(
            past(Some(2), Some(99), 0).as_deref(),
            Ok("Showing lines 2-3 of 3\nb\nc")
        );
        assert_eq!(
            past(None, None, 500),
            Err("invalid ByteOffset: offset 500 is beyond the content length (5 bytes) of lines 1-3".into())
        );
    }
}
