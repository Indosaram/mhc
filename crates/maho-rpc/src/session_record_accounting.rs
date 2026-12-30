//! The shared writer's queue nodes and their running totals (senpi `session-record-accounting.ts`).
//!
//! Every queued record carries its serialized JSONL line and that line's byte length, measured once when the record
//! is appended or replaced. The linked-queue mutations own the retained totals, so `bufferedRecordCount` and
//! `bufferedByteLength` are O(1) and a burst of records costs a linear number of serializations. In-flight records
//! are counted by the writer, not here.
use serde_json::Value;
use std::collections::VecDeque;

/// One queued record with its frozen line (senpi `QueueNode`). The queue order is the `VecDeque` order, so the
/// upstream `previous`/`next` links are implicit.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueNode {
    pub value: Value,
    pub line: String,
    pub byte_length: usize,
    pub key: Option<String>,
    /// True when `value` was updated in place via delta coalescing without yet re-serializing `line`.
    pub dirty: bool,
}

impl QueueNode {
    /// Materializes `self.line` if it was deferred while coalescing deltas.
    // PERF-DIVERGENCE(senpi session-record-accounting): upstream eagerly stringifies on every delta
    // merge; we defer `serde_json::to_string` until the node is popped or its line is read while
    // keeping `byte_length` exact on every coalesce.
    pub fn ensure_line(&mut self) -> Result<&str, serde_json::Error> {
        if self.dirty {
            let line = crate::jsonl::serialize_json_line(&self.value)?;
            debug_assert_eq!(line.len(), self.byte_length);
            self.byte_length = line.len();
            self.line = line;
            self.dirty = false;
        }
        Ok(&self.line)
    }
}

/// Returns the exact UTF-8 byte length that `serde_json::to_string` emits for the contents of
/// `text` inside a JSON string literal (excluding the surrounding quotes).
pub(crate) fn json_escaped_str_len(text: &str) -> usize {
    let mut extra = 0usize;
    for &byte in text.as_bytes() {
        if byte < 0x20 {
            extra += match byte {
                b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 1,
                _ => 5,
            };
        } else if byte == b'"' || byte == b'\\' {
            extra += 1;
        }
    }
    text.len() + extra
}

/// The retained totals of every linked queue (senpi `SessionRecordAccounting`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SessionRecordAccounting {
    pub count: usize,
    pub bytes: usize,
}

impl SessionRecordAccounting {
    /// Appends `value` at the tail of `queue`, serializing it once.
    pub fn append(
        &mut self,
        queue: &mut VecDeque<QueueNode>,
        value: Value,
        key: Option<String>,
    ) -> Result<(), serde_json::Error> {
        let line = crate::jsonl::serialize_json_line(&value)?;
        self.append_line(queue, value, line, key);
        Ok(())
    }

    /// [`Self::append`] with the line the caller already serialized for `value`.
    pub fn append_line(
        &mut self,
        queue: &mut VecDeque<QueueNode>,
        value: Value,
        line: String,
        key: Option<String>,
    ) {
        let byte_length = line.len();
        queue.push_back(QueueNode {
            value,
            line,
            byte_length,
            key,
            dirty: false,
        });
        self.count += 1;
        self.bytes += byte_length;
    }

    /// Re-serializes a node whose value changed in place, keeping the byte total exact.
    pub fn replace(&mut self, node: &mut QueueNode) -> Result<(), serde_json::Error> {
        let line = crate::jsonl::serialize_json_line(&node.value)?;
        self.bytes = self.bytes + line.len() - node.byte_length;
        node.byte_length = line.len();
        node.line = line;
        node.dirty = false;
        Ok(())
    }

    /// Records an in-place delta append without re-serializing `node.value`, keeping `self.bytes` exact.
    // PERF-DIVERGENCE(senpi session-record-accounting): upstream calls `JSON.stringify` on the full
    // merged record for every coalesced delta; we add the exact O(|delta|) JSON-escaped byte increment
    // and mark the node dirty until `ensure_line()` on pop.
    pub fn add_delta_bytes(&mut self, node: &mut QueueNode, delta_bytes: usize) {
        node.byte_length += delta_bytes;
        self.bytes += delta_bytes;
        node.dirty = true;
    }

    /// Removes the node at `index` from `queue` and from the totals.
    pub fn unlink(&mut self, queue: &mut VecDeque<QueueNode>, index: usize) -> Option<QueueNode> {
        let node = queue.remove(index)?;
        self.count -= 1;
        self.bytes -= node.byte_length;
        Some(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn totals_follow_append_replace_and_unlink_exactly() {
        let mut accounting = SessionRecordAccounting::default();
        let mut queue = VecDeque::new();
        accounting
            .append(&mut queue, json!({"text":"é"}), None)
            .unwrap();
        accounting
            .append(&mut queue, json!({"n":1}), Some("k".into()))
            .unwrap();
        let sum = |queue: &VecDeque<QueueNode>| -> usize {
            queue.iter().map(|node| node.line.len()).sum()
        };
        assert_eq!((accounting.count, accounting.bytes), (2, sum(&queue)));
        queue[0].value = json!({"text":"éééé"});
        accounting.replace(&mut queue[0]).unwrap();
        assert_eq!(queue[0].line, "{\"text\":\"éééé\"}\n");
        assert_eq!(accounting.bytes, sum(&queue));
        let removed = accounting.unlink(&mut queue, 1).unwrap();
        assert_eq!(removed.key.as_deref(), Some("k"));
        assert_eq!((accounting.count, accounting.bytes), (1, sum(&queue)));
        assert!(accounting.unlink(&mut queue, 5).is_none());
        accounting.unlink(&mut queue, 0).unwrap();
        assert_eq!(accounting, SessionRecordAccounting::default());
    }

    #[test]
    fn json_escaped_str_len_matches_serde_json_for_all_ascii_and_unicode() {
        for byte in 0u8..=0x7f {
            let s = String::from(byte as char);
            let serialized = serde_json::to_string(&s).unwrap();
            assert_eq!(
                json_escaped_str_len(&s),
                serialized.len() - 2,
                "mismatch for ASCII byte 0x{byte:02x}"
            );
        }
        let mixed = "a\"b\\c\x08\x0c\n\r\t\x00\x01\x1f\x7f日本語🚀✨\u{2028}\u{2029}";
        let serialized = serde_json::to_string(mixed).unwrap();
        assert_eq!(json_escaped_str_len(mixed), serialized.len() - 2);
    }
}
