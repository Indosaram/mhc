//! Strict decoding of text files.

/// Why [`decode_text`] refused the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotText {
    /// No byte order mark, and not UTF-8 from this byte on.
    InvalidUtf8 { offset: usize },
    /// UTF-16 with half a code unit at the end.
    OddUtf16Length,
    /// UTF-16 with a surrogate that has no partner.
    LoneSurrogate,
}

impl std::fmt::Display for NotText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUtf8 { offset } => write!(f, "not UTF-8 text (byte {offset})"),
            Self::OddUtf16Length => f.write_str("incomplete UTF-16 text (odd number of bytes)"),
            Self::LoneSurrogate => f.write_str("invalid UTF-16 text (unpaired surrogate)"),
        }
    }
}

impl std::error::Error for NotText {}

/// Decodes UTF-8, or UTF-16 that starts with a byte order mark. The mark is not part of the
/// result. Nothing is replaced: bytes that do not decode are an error.
pub fn decode_text(bytes: &[u8]) -> Result<String, NotText> {
    if let Some(units) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(units, u16::from_le_bytes);
    }
    if let Some(units) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(units, u16::from_be_bytes);
    }
    let mark = "\u{FEFF}".as_bytes();
    let (text, skipped) = match bytes.strip_prefix(mark) {
        Some(text) => (text, mark.len()),
        None => (bytes, 0),
    };
    std::str::from_utf8(text)
        .map(str::to_owned)
        .map_err(|error| NotText::InvalidUtf8 {
            offset: skipped + error.valid_up_to(),
        })
}

/// Decodes UTF-16 without its byte order mark; `unit` puts the two bytes of a code unit together.
pub fn decode_utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, NotText> {
    let (pairs, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(NotText::OddUtf16Length);
    }
    let units: Vec<u16> = pairs.iter().map(|pair| unit(*pair)).collect();
    String::from_utf16(&units).map_err(|_| NotText::LoneSurrogate)
}
