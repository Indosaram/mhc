//! Byte-level Server-Sent Events (SSE) frame boundary scanners.
//!
//! Each provider preserves its exact upstream delimiter grammar while scanning
//! incrementally from an offset cursor so slow/trickle chunks never rescan from
//! byte 0 and burst chunks drain once per network chunk.

/// Longest alternative in the 8-pattern CRLF/CR/LF SSE boundary grammar (`\r\n\r\n`).
pub(crate) const MAX_SSE_BOUNDARY_LEN: usize = 4;

/// Length of the SSE boundary starting at the head of `bytes`, trying the alternatives of
/// `\r\n\r\n|\r\n\r|\r\n\n|\r\r\n|\n\r\n|\r\r|\n\r|\n\n` in that exact order.
#[inline]
fn sse_boundary_len_at(bytes: &[u8]) -> Option<usize> {
    match bytes {
        [b'\r', b'\n', b'\r', b'\n', ..] => Some(4),
        [b'\r', b'\n', b'\r', ..] | [b'\r', b'\n', b'\n', ..] | [b'\r', b'\r', b'\n', ..] => {
            Some(3)
        }
        [b'\n', b'\r', b'\n', ..] => Some(3),
        [b'\r', b'\r', ..] | [b'\n', b'\r', ..] | [b'\n', b'\n', ..] => Some(2),
        _ => None,
    }
}

/// Finds the first 8-pattern SSE boundary at or after `from`; returns `(index, length)`.
/// The pattern has no anchors or lookaround, so a match starting at `from` or later is the
/// same as a full-buffer search when no match starts before `from`.
// PERF-DIVERGENCE(senpi openai-responses-shared.ts, mistral-conversations.ts): upstream splits frames with a regex; this port scans bytes from an offset cursor, trying the same alternatives in the same order at each position. Output is identical.
pub(crate) fn find_sse_boundary(buffer: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = buffer.as_bytes();
    (from..bytes.len())
        .find_map(|index| sse_boundary_len_at(&bytes[index..]).map(|length| (index, length)))
}

/// Where to resume the 8-pattern boundary search after a miss over the whole of `buffer`: no
/// match can start earlier than `MAX_SSE_BOUNDARY_LEN` bytes before the end, aligned down to
/// a char boundary.
pub(crate) fn sse_boundary_resume_offset(buffer: &str) -> usize {
    let mut offset = buffer.len().saturating_sub(MAX_SSE_BOUNDARY_LEN);
    while !buffer.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Finds the earliest end offset (`split`) of `b"\n\n"` (`index + 2`) or `b"\n\r\n"`
/// (`index + 3`) at or after `from`.
///
/// Because `b"\n\r\n"` has `b'\r'` at offset +1, `b"\n\n"` can never overlap it with an
/// earlier end offset, so the earliest start position always has the earliest end offset.
// PERF-DIVERGENCE(senpi pi-messages.ts): upstream scans from byte 0 for `\n\n` and `\n\r\n` on every chunk; this port scans bytes in a single pass from `from`. Frame boundaries are identical.
pub(crate) fn find_lf_or_crlf_event_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            match bytes.get(i + 1) {
                Some(&b'\n') => return Some(i + 2),
                Some(&b'\r') if bytes.get(i + 2) == Some(&b'\n') => return Some(i + 3),
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Resume offset after a miss in [`find_lf_or_crlf_event_end`]: the longest incomplete prefix
/// of `b"\n\n"` or `b"\n\r\n"` is 2 bytes (`b"\n\r"`).
#[inline]
pub(crate) fn lf_or_crlf_event_resume_offset(len: usize) -> usize {
    len.saturating_sub(2)
}

/// Finds the first `b'\n'` byte at or after `from`, returning its absolute index in `bytes`.
// PERF-DIVERGENCE(senpi openai-completions.ts): upstream rescans from byte 0 per chunk; this port resumes from `from` so trickle chunks stay O(N). Line boundaries are identical.
#[inline]
pub(crate) fn find_lf(bytes: &[u8], from: usize) -> Option<usize> {
    bytes
        .get(from..)?
        .iter()
        .position(|&b| b == b'\n')
        .map(|rel| from + rel)
}

#[cfg(test)]
mod tests {
    use super::{
        find_lf, find_lf_or_crlf_event_end, find_sse_boundary, lf_or_crlf_event_resume_offset,
        sse_boundary_resume_offset,
    };

    #[test]
    fn pi_boundary_scan_matches_windows_min_for_every_short_input() {
        let alphabet: [u8; 3] = [b'\r', b'\n', b'a'];
        let mut inputs: Vec<Vec<u8>> = vec![Vec::new()];
        let mut level: Vec<Vec<u8>> = vec![Vec::new()];
        for _ in 0..7 {
            level = level
                .iter()
                .flat_map(|prefix| {
                    alphabet.iter().map(move |&b| {
                        let mut next = prefix.clone();
                        next.push(b);
                        next
                    })
                })
                .collect();
            inputs.extend(level.iter().cloned());
        }
        for input in &inputs {
            for from in 0..=input.len() {
                let actual = find_lf_or_crlf_event_end(input, from);
                let tail = &input[from..];
                let expected = tail
                    .windows(2)
                    .position(|pair| pair == b"\n\n")
                    .map(|idx| from + idx + 2)
                    .into_iter()
                    .chain(
                        tail.windows(3)
                            .position(|triple| triple == b"\n\r\n")
                            .map(|idx| from + idx + 3),
                    )
                    .min();
                assert_eq!(actual, expected, "input {input:?} from {from}");
            }
        }
    }

    #[test]
    fn resume_offsets_preserve_all_split_boundaries() {
        let input = b"a\n\nb\n\r\nc\r\n\r\nd\r\n\re\r\n\nf\r\r\ng\n\r\nh\r\ri\n\rj\n\nk";
        for chunk_len in [1usize, 2, 3, 4, 5, 7] {
            let mut buf = Vec::new();
            let mut search_from = 0;
            let mut splits = Vec::new();
            for chunk in input.chunks(chunk_len) {
                buf.extend_from_slice(chunk);
                let mut pos = 0;
                let mut scan_from = search_from;
                while let Some(split) = find_lf_or_crlf_event_end(&buf, scan_from) {
                    splits.push(buf[pos..split].to_vec());
                    pos = split;
                    scan_from = pos;
                }
                if pos > 0 {
                    buf.drain(..pos);
                }
                search_from = lf_or_crlf_event_resume_offset(buf.len());
            }

            let mut expected = Vec::new();
            let mut ref_buf = Vec::new();
            for chunk in input.chunks(chunk_len) {
                ref_buf.extend_from_slice(chunk);
                while let Some(split) = ref_buf
                    .windows(2)
                    .position(|pair| pair == b"\n\n")
                    .map(|index| index + 2)
                    .into_iter()
                    .chain(
                        ref_buf
                            .windows(3)
                            .position(|triple| triple == b"\n\r\n")
                            .map(|index| index + 3),
                    )
                    .min()
                {
                    expected.push(ref_buf[..split].to_vec());
                    ref_buf.drain(..split);
                }
            }
            assert_eq!(splits, expected, "pi chunk_len={chunk_len}");
            assert_eq!(buf, ref_buf, "pi tail chunk_len={chunk_len}");
        }

        // Also verify 8-pattern resume offset with UTF-8 multibyte chars at tail
        let s = "hello\u{1f600}";
        let off = sse_boundary_resume_offset(s);
        assert!(s.is_char_boundary(off));
        assert_eq!(find_sse_boundary("a\r\n\r\nb", 0), Some((1, 4)));
        assert_eq!(find_lf(b"abc\ndef\n", 4), Some(7));
        assert_eq!(find_lf(b"abc\n", 4), None);
    }
}
