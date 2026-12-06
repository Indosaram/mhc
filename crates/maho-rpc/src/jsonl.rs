//! Strict LF framing, ported from modes/rpc/jsonl.ts.

pub use maho_rpc_proto::jsonl::*;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    async fn attached_reader_frames_lf_lines_and_discards_an_oversized_record() {
        use tokio::io::AsyncWriteExt;
        let (mut client, host) = tokio::io::duplex(64);
        let (lines_tx, mut lines_rx) = tokio::sync::mpsc::unbounded_channel();
        let (oversized_tx, mut oversized_rx) = tokio::sync::mpsc::unbounded_channel();
        let _handle = attach_jsonl_line_reader(
            host,
            move |line| {
                let _ = lines_tx.send(line);
            },
            4,
            move || {
                let _ = oversized_tx.send(());
            },
        )
        .unwrap();
        client.write_all(b"ab\ncd\r\nefghij\nkl\n").await.unwrap();
        client.shutdown().await.unwrap();
        drop(client);
        let mut lines = Vec::new();
        while let Some(line) = lines_rx.recv().await {
            lines.push(line);
        }
        assert_eq!(lines, vec!["ab".to_string(), "cd".into(), "kl".into()]);
        assert_eq!(oversized_rx.try_recv(), Ok(()));
        assert!(oversized_rx.try_recv().is_err());
    }
    #[tokio::test]
    async fn attached_reader_flushes_an_unterminated_record_at_eof() {
        use tokio::io::AsyncWriteExt;
        let (mut client, host) = tokio::io::duplex(64);
        let (lines_tx, mut lines_rx) = tokio::sync::mpsc::unbounded_channel();
        let _handle = attach_jsonl_line_reader(
            host,
            move |line| {
                let _ = lines_tx.send(line);
            },
            MAX_RPC_LINE_CHARACTERS,
            || {},
        )
        .unwrap();
        client.write_all(b"{\r").await.unwrap();
        drop(client);
        assert_eq!(lines_rx.recv().await, Some("{".into()));
        assert_eq!(lines_rx.recv().await, None);
    }
    #[test]
    fn attached_reader_rejects_a_zero_limit() {
        let (client, host) = tokio::io::duplex(8);
        assert!(attach_jsonl_line_reader(host, |_| {}, 0, || {}).is_err());
        drop(client);
    }
    #[test]
    fn serializes_unicode_separators() {
        let line = serialize_json_line(&json!({"text":"a\u{2028}b\u{2029}c"})).unwrap();
        assert_eq!(line, "{\"text\":\"a\u{2028}b\u{2029}c\"}\n");
    }
    #[test]
    fn splits_only_lf() {
        let mut reader = JsonlLineReader::default();
        assert_eq!(
            reader.push("a\u{2028}b\u{2029}c\n".as_bytes()),
            vec![LineRecord::Line("a\u{2028}b\u{2029}c".into())]
        );
    }
    #[test]
    fn handles_crlf() {
        let mut reader = JsonlLineReader::default();
        assert_eq!(
            reader.push(b"a\r\nb\r\n"),
            vec![LineRecord::Line("a".into()), LineRecord::Line("b".into())]
        );
    }
    #[test]
    fn emits_unterminated_record_at_eof() {
        let mut reader = JsonlLineReader::default();
        assert!(reader.push(b"{}\r").is_empty());
        assert_eq!(reader.finish(), vec![LineRecord::Line("{}".into())]);
    }
    #[test]
    fn resynchronizes_once_after_oversized_record() {
        let mut reader = JsonlLineReader::new(8).unwrap();
        assert_eq!(reader.push(b"123456789"), vec![LineRecord::Oversized]);
        assert_eq!(
            reader.push(b"discarded\n{}\n"),
            vec![LineRecord::Line("{}".into())]
        );
    }
    #[test]
    fn accepts_fully_escaped_maximum_message() {
        let line = serialize_json_line(&json!({"type":"prompt","message":"\0".repeat(1_000_000)}))
            .unwrap();
        let mut reader = JsonlLineReader::new(MAX_RPC_LINE_CHARACTERS).unwrap();
        assert_eq!(
            reader.push(line.as_bytes()),
            vec![LineRecord::Line(line.trim_end_matches('\n').into())]
        );
    }
    #[test]
    fn split_utf8_is_decoded_before_counting_utf16() {
        let mut reader = JsonlLineReader::new(2).unwrap();
        let bytes = "😀\n".as_bytes();
        assert!(reader.push(&bytes[..2]).is_empty());
        assert_eq!(
            reader.push(&bytes[2..]),
            vec![LineRecord::Line("😀".into())]
        );
    }
    #[test]
    fn unfinished_utf8_becomes_replacement_at_eof() {
        let mut reader = JsonlLineReader::default();
        assert!(reader.push(&[0xf0, 0x9f]).is_empty());
        assert_eq!(reader.finish(), vec![LineRecord::Line("\u{fffd}".into())]);
    }
    #[test]
    fn utf16_limit_rejects_astral_scalar_and_recovers() {
        let mut reader = JsonlLineReader::new(1).unwrap();
        assert_eq!(
            reader.push("😀\na\n".as_bytes()),
            vec![LineRecord::Oversized, LineRecord::Line("a".into())]
        );
    }
}
