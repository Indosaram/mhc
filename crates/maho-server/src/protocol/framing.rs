use thiserror::Error;

pub const DEFAULT_MAX_FRAME_LENGTH: u32 = 16 * 1024 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
#[error("{0}")]
pub struct FrameError(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    Ended,
    Failed,
}

#[cfg(not(kani))]
fn oversize_error_message(length: u32, max_frame_length: u32) -> String {
    format!("Frame length {length} exceeds configured limit of {max_frame_length}")
}

#[cfg(kani)]
fn oversize_error_message(_length: u32, _max_frame_length: u32) -> String {
    String::from("Frame length exceeds configured limit")
}

pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    let length = u32::try_from(payload.len())
        .map_err(|_| FrameError("Frame payload exceeds the unsigned 32-bit length limit".into()))?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

pub struct FrameDecoder {
    header: [u8; 4],
    header_length: usize,
    max_frame_length: u32,
    payload: Vec<u8>,
    expected: Option<usize>,
    state: State,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FRAME_LENGTH)
    }
}

impl FrameDecoder {
    pub fn new(max_frame_length: u32) -> Self {
        Self {
            header: [0; 4],
            header_length: 0,
            max_frame_length,
            payload: Vec::new(),
            expected: None,
            state: State::Open,
        }
    }

    fn check_open(&self) -> Result<(), FrameError> {
        match self.state {
            State::Open => Ok(()),
            State::Ended => Err(FrameError("Frame decoder has ended".into())),
            State::Failed => Err(FrameError("Frame decoder has failed".into())),
        }
    }

    fn fail(&mut self, message: String) -> FrameError {
        self.state = State::Failed;
        self.header_length = 0;
        self.payload.clear();
        self.expected = None;
        FrameError(message)
    }

    pub fn push(&mut self, mut chunk: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        self.check_open()?;
        let mut frames = Vec::new();
        while !chunk.is_empty() {
            if self.expected.is_none() {
                let count = (4 - self.header_length).min(chunk.len());
                self.header[self.header_length..self.header_length + count]
                    .copy_from_slice(&chunk[..count]);
                self.header_length += count;
                chunk = &chunk[count..];
                if self.header_length < 4 {
                    continue;
                }
                self.header_length = 0;
                let length = u32::from_be_bytes(self.header);
                if length > self.max_frame_length {
                    return Err(self.fail(oversize_error_message(length, self.max_frame_length)));
                }
                if length == 0 {
                    frames.push(Vec::new());
                    continue;
                }
                self.expected = Some(
                    usize::try_from(length)
                        .map_err(|_| self.fail("Frame length cannot fit in memory".into()))?,
                );
            }
            if let Some(expected) = self.expected {
                let count = (expected - self.payload.len()).min(chunk.len());
                // Grow only with received bytes, never from an untrusted declared length.
                self.payload.extend_from_slice(&chunk[..count]);
                chunk = &chunk[count..];
                if self.payload.len() == expected {
                    frames.push(std::mem::take(&mut self.payload));
                    self.expected = None;
                }
            }
        }
        Ok(frames)
    }

    pub fn end(&mut self) -> Result<(), FrameError> {
        self.check_open()?;
        if self.header_length != 0 || self.expected.is_some() {
            return Err(self.fail("Truncated frame at end of stream".into()));
        }
        self.state = State::Ended;
        Ok(())
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::{FrameDecoder, State, encode_frame};

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_frame_roundtrip_fixed_2() {
        let payload: [u8; 2] = kani::any();

        let encoded = match encode_frame(&payload) {
            Ok(frame) => frame,
            Err(_) => panic!("2-byte payload must encode"),
        };
        assert_eq!(encoded.len(), 6);
        assert_eq!(
            u32::from_be_bytes([encoded[0], encoded[1], encoded[2], encoded[3]]),
            2
        );

        let mut decoder = FrameDecoder::new(4);
        let frames = match decoder.push(&encoded) {
            Ok(f) => f,
            Err(_) => panic!("valid 2-byte frame must decode"),
        };
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].as_slice(), &payload);
        assert!(decoder.end().is_ok());
        assert_eq!(decoder.state, State::Ended);
        assert!(decoder.push(&[]).is_err());
        assert!(decoder.end().is_err());
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_frame_zero_length_emits_empty() {
        let max_len: u32 = kani::any();
        let mut decoder = FrameDecoder::new(max_len);
        let frames = match decoder.push(&[0, 0, 0, 0]) {
            Ok(f) => f,
            Err(_) => panic!("zero-length frame must succeed for any max_frame_length"),
        };
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_empty());
        assert_eq!(decoder.state, State::Open);
        assert_eq!(decoder.header_length, 0);
        assert!(decoder.expected.is_none());
        assert!(decoder.end().is_ok());
        assert_eq!(decoder.state, State::Ended);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_frame_truncated_header_fails_closed() {
        let byte: u8 = kani::any();
        let mut decoder = FrameDecoder::new(16);
        let frames = match decoder.push(&[byte]) {
            Ok(f) => f,
            Err(_) => panic!("1-byte partial header must not fail during push"),
        };
        assert!(frames.is_empty());
        assert_eq!(decoder.header_length, 1);
        assert!(decoder.end().is_err());
        assert_eq!(decoder.state, State::Failed);
        assert!(decoder.push(&[]).is_err());
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_frame_oversize_fails_closed() {
        let declared: u32 = 5;
        let max_len: u32 = kani::any();
        kani::assume(max_len < declared);

        let mut decoder = FrameDecoder::new(max_len);
        let header = declared.to_be_bytes();
        assert!(decoder.push(&header).is_err());
        assert_eq!(decoder.state, State::Failed);
        assert_eq!(decoder.header_length, 0);
        assert!(decoder.expected.is_none());
        assert!(decoder.payload.is_empty());
        // State::Failed is absorbing.
        assert!(decoder.push(&[]).is_err());
        assert_eq!(decoder.state, State::Failed);
        assert!(decoder.end().is_err());
        assert_eq!(decoder.state, State::Failed);
    }
}
