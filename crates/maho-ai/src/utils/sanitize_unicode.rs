//! Port of senpi packages/ai/src/utils/sanitize-unicode.ts.
//!
//! Rust `str` cannot hold unpaired surrogates, so the TS sanitizer operates on UTF-16 input here.

use std::borrow::Cow;

/// Removes unpaired UTF-16 surrogates and decodes the rest.
pub fn sanitize_surrogates_utf16(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .filter_map(Result::ok)
        .collect()
}

/// A `str` is already surrogate-free; returned unchanged for call-site parity.
// PERF-DIVERGENCE(senpi packages/ai/src/utils/sanitize-unicode.ts): sanitizeSurrogates returns a new string; ours borrows the input, since a Rust `str` has no unpaired surrogates to strip.
pub fn sanitize_surrogates(text: &str) -> Cow<'_, str> {
    Cow::Borrowed(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_unpaired_keeps_pairs() {
        let mut units: Vec<u16> = "Hello 🙈 World".encode_utf16().collect();
        assert_eq!(sanitize_surrogates_utf16(&units), "Hello 🙈 World");
        units = "Text "
            .encode_utf16()
            .chain([0xD83D])
            .chain(" here".encode_utf16())
            .collect();
        assert_eq!(sanitize_surrogates_utf16(&units), "Text  here");
        units = vec![0xDC00, 0x61];
        assert_eq!(sanitize_surrogates_utf16(&units), "a");
        assert!(matches!(sanitize_surrogates("ok"), Cow::Borrowed("ok")));
    }
}
