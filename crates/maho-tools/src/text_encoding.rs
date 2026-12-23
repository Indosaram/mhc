//! Text encodings the file tools understand: UTF-8, UTF-16 with a byte order mark and CP949.
//!
//! SAFETY-DIVERGENCE(senpi tools/edit-core.ts): upstream decodes every file as lossy UTF-8, so an edit turns each
//! byte of a CP949 or UTF-16 file it cannot decode into U+FFFD; mhc decodes such a file, writes it back in its own
//! encoding and refuses to edit text it cannot decode without loss.

use encoding_rs::{EUC_KR, EncoderResult};
use std::borrow::Cow;
use std::str::Utf8Error;

const UTF16_LE_BOM: [u8; 2] = [0xff, 0xfe];
const UTF16_BE_BOM: [u8; 2] = [0xfe, 0xff];

/// How a file stores its text. The UTF-16 variants always carry a byte order mark, which is not part of the text;
/// a UTF-8 byte order mark stays in the text as U+FEFF.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextEncoding {
    #[default]
    Utf8,
    Utf16Le,
    Utf16Be,
    Cp949,
}

impl TextEncoding {
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Cp949 => "CP949",
        }
    }

    /// The name with a hint that CP949, which has no marker in the file, is only a guess.
    pub fn detected_name(self) -> &'static str {
        match self {
            Self::Cp949 => "CP949 (guessed)",
            Self::Utf8 | Self::Utf16Le | Self::Utf16Be => self.name(),
        }
    }

    /// The file bytes for `text`, or the first character this encoding cannot store.
    pub fn encode(self, text: &str) -> Result<Vec<u8>, char> {
        match self {
            Self::Utf8 => Ok(text.as_bytes().to_vec()),
            Self::Utf16Le => Ok(UTF16_LE_BOM
                .into_iter()
                .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
                .collect()),
            Self::Utf16Be => Ok(UTF16_BE_BOM
                .into_iter()
                .chain(text.encode_utf16().flat_map(u16::to_be_bytes))
                .collect()),
            Self::Cp949 => encode_cp949(text),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedText<'a> {
    pub text: Cow<'a, str>,
    pub encoding: TextEncoding,
}

/// Decodes a file whose encoding is certain or passes the CP949 guess, and only when encoding the text again gives
/// back the same bytes. The error says where the bytes stop being UTF-8.
pub fn decode_text(bytes: &[u8]) -> Result<DecodedText<'_>, Utf8Error> {
    let not_utf8 = match std::str::from_utf8(bytes) {
        Ok(text) => {
            return Ok(DecodedText {
                text: Cow::Borrowed(text),
                encoding: TextEncoding::Utf8,
            });
        }
        Err(error) => error,
    };
    let decoded = if let Some(units) = bytes.strip_prefix(&UTF16_LE_BOM) {
        // FF FE 00 00 is the UTF-32 LE byte order mark.
        if units.starts_with(&[0, 0]) {
            None
        } else {
            decode_utf16(units, u16::from_le_bytes).map(|text| (TextEncoding::Utf16Le, text))
        }
    } else if let Some(units) = bytes.strip_prefix(&UTF16_BE_BOM) {
        decode_utf16(units, u16::from_be_bytes).map(|text| (TextEncoding::Utf16Be, text))
    } else {
        decode_cp949(bytes).map(|text| (TextEncoding::Cp949, text))
    };
    match decoded {
        Some((encoding, text)) if encoding.encode(&text).is_ok_and(|again| again == bytes) => {
            Ok(DecodedText { text, encoding })
        }
        _ => Err(not_utf8),
    }
}

fn decode_utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Option<Cow<'static, str>> {
    let (pairs, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let units: Vec<u16> = pairs.iter().map(|pair| unit(*pair)).collect();
    String::from_utf16(&units).ok().map(Cow::Owned)
}

/// CP949 has no marker, so it must decode without an error, hold a Hangul syllable and have no NUL.
fn decode_cp949(bytes: &[u8]) -> Option<Cow<'_, str>> {
    if bytes.contains(&0) {
        return None;
    }
    EUC_KR
        .decode_without_bom_handling_and_without_replacement(bytes)
        .filter(|text| text.contains(|c: char| ('\u{ac00}'..='\u{d7a3}').contains(&c)))
}

fn encode_cp949(text: &str) -> Result<Vec<u8>, char> {
    let mut encoder = EUC_KR.new_encoder();
    let mut bytes = Vec::with_capacity(text.len() + 1);
    let mut rest = text;
    loop {
        let (result, read) =
            encoder.encode_from_utf8_to_vec_without_replacement(rest, &mut bytes, true);
        rest = &rest[read..];
        match result {
            EncoderResult::InputEmpty => return Ok(bytes),
            EncoderResult::OutputFull => bytes.reserve(rest.len() + 4),
            EncoderResult::Unmappable(character) => return Err(character),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(bytes: &[u8]) -> Option<(String, TextEncoding)> {
        decode_text(bytes)
            .ok()
            .map(|decoded| (decoded.text.into_owned(), decoded.encoding))
    }

    #[test]
    fn each_supported_encoding_is_detected_and_round_trips() {
        let cases: [(&[u8], &str, TextEncoding); 6] = [
            (b"", "", TextEncoding::Utf8),
            (
                "\u{feff}한글\n".as_bytes(),
                "\u{feff}한글\n",
                TextEncoding::Utf8,
            ),
            (
                b"\xff\xfea\0\x5c\xd5\r\0\n\0",
                "a한\r\n",
                TextEncoding::Utf16Le,
            ),
            (
                b"\xfe\xff\0a\xd5\x5c\0\r\0\n",
                "a한\r\n",
                TextEncoding::Utf16Be,
            ),
            (
                b"\xff\xfe\x3d\xd8\x00\xde",
                "\u{1f600}",
                TextEncoding::Utf16Le,
            ),
            (
                b"\xc7\xd1\xb1\xdb\r\nabc\r\n",
                "한글\r\nabc\r\n",
                TextEncoding::Cp949,
            ),
        ];
        for (bytes, text, encoding) in cases {
            assert_eq!(decoded(bytes), Some((text.to_owned(), encoding)));
            assert_eq!(encoding.encode(text).as_deref(), Ok(bytes));
        }
    }

    #[test]
    fn bytes_that_are_no_supported_text_are_refused() {
        let cases: [&[u8]; 7] = [
            // Latin-1
            b"caf\xe9\n",
            // CP949 without a Hangul syllable (a full-width comma)
            b"\xa3\xac\n",
            // CP949 with a NUL
            b"\xc7\xd1\0",
            // UTF-16 with an odd length, and with a lone surrogate
            b"\xff\xfea",
            b"\xff\xfe\x3d\xd8a\0",
            // UTF-32 LE
            b"\xff\xfe\0\0a\0\0\0",
            // UTF-16 without a byte order mark
            b"\x5c\xd5\0\xac",
        ];
        for bytes in cases {
            assert_eq!(decoded(bytes), None, "{bytes:x?}");
        }
        let error = decode_text(b"caf\xe9\n").expect_err("Latin-1");
        assert_eq!(error.valid_up_to(), 3);
    }

    #[test]
    fn cp949_names_the_character_it_cannot_store() {
        assert_eq!(
            TextEncoding::Cp949.encode("한\u{1f600}글"),
            Err('\u{1f600}')
        );
        assert_eq!(TextEncoding::Cp949.encode("똠"), Ok(vec![0x8c, 0x63]));
    }
}
