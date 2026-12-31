//! Port of senpi packages/coding-agent/src/core/session-resident-store.ts.
//!
//! Large strings reachable from a session entry are replaced by a content-hash token and kept
//! resident (or spilled to a blob directory) so the in-memory mirror stays small. The JSONL file
//! remains the authority for every entry: materialize() rehydrates from the resident map, then the
//! blob directory, and otherwise leaves the token for the caller's JSONL recovery.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const RESIDENT_STRING_MIN_BYTES: usize = 32 * 1024;
/// The smallest string any caller externalizes (the idle release and the session load).
pub(crate) const SMALLEST_RESIDENT_STRING_BYTES: usize = 1024;
/// Stands in for a resident string whose text is in neither the store, its blob nor the session
/// file, so the token is never read as text.
pub const LOST_RESIDENT_TEXT: &str =
    "[content lost: it was kept only in the session directory, which was deleted]";
const DEFAULT_RESIDENT_STRING_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// Marks a token that carries a packed JSON value itself instead of a content hash (hashes are hex,
/// so no hash token starts with it).
const PACKED_JSON_MARK: &str = "json:";
/// Shared with extensions, whose resident-form keep predicates must recognize a token.
pub use maho_ext_api::RESIDENT_STRING_PREFIX;
pub(crate) use maho_ext_api::contains_resident_token;

pub type BlobsDirProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub type MissingStringCallback<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResidentStoreStats {
    pub blob_count: usize,
    pub blob_bytes: usize,
    pub evicted_count: usize,
    pub evicted_bytes: usize,
}

#[derive(Clone)]
pub struct ResidentStringStore {
    inner: Arc<Mutex<ResidentStoreInner>>,
    /// Held across a whole spill (including its blob writes, which run outside `inner`) and across
    /// every removal of the blob directory, so a directory is never removed under a running spill
    /// and a spill never writes into a directory removed after it started. Order: this, then
    /// `inner`.
    spill_lock: Arc<Mutex<()>>,
    max_bytes: usize,
    blobs_dir: Option<BlobsDirProvider>,
}

struct LruNode {
    id: String,
    value: Arc<String>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// PERF-DIVERGENCE(senpi session-resident-store.ts): upstream uses JS `Map` whose delete+set
/// and oldest-key removal are O(1); `IndexMap::shift_remove_index(0)` and `move_index` are O(N),
/// making budget eviction quadratic across tens of thousands of strings. An intrusive doubly-linked
/// slab keyed by a `HashMap` restores O(1) touch, insert, and front eviction with identical LRU
/// order.
#[derive(Default)]
struct ResidentLruMap {
    index: HashMap<String, usize>,
    nodes: Vec<Option<LruNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl ResidentLruMap {
    fn new() -> Self {
        Self::default()
    }

    fn len(&self) -> usize {
        self.index.len()
    }

    fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    fn unlink(&mut self, slot: usize) {
        let (prev, next) = {
            let Some(node) = self.nodes.get(slot).and_then(Option::as_ref) else {
                return;
            };
            (node.prev, node.next)
        };
        match prev {
            Some(prev_slot) => {
                if let Some(prev_node) = self.nodes.get_mut(prev_slot).and_then(Option::as_mut) {
                    prev_node.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(next_slot) => {
                if let Some(next_node) = self.nodes.get_mut(next_slot).and_then(Option::as_mut) {
                    next_node.prev = prev;
                }
            }
            None => self.tail = prev,
        }
        if let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) {
            node.prev = None;
            node.next = None;
        }
    }

    fn link_tail(&mut self, slot: usize) {
        let old_tail = self.tail;
        if let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) {
            node.prev = old_tail;
            node.next = None;
        }
        match old_tail {
            Some(tail_slot) => {
                if let Some(tail_node) = self.nodes.get_mut(tail_slot).and_then(Option::as_mut) {
                    tail_node.next = Some(slot);
                }
            }
            None => self.head = Some(slot),
        }
        self.tail = Some(slot);
    }

    fn link_head(&mut self, slot: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) {
            node.prev = None;
            node.next = old_head;
        }
        match old_head {
            Some(head_slot) => {
                if let Some(head_node) = self.nodes.get_mut(head_slot).and_then(Option::as_mut) {
                    head_node.prev = Some(slot);
                }
            }
            None => self.tail = Some(slot),
        }
        self.head = Some(slot);
    }

    fn alloc_slot(&mut self, node: LruNode) -> usize {
        if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        }
    }

    fn touch(&mut self, id: &str) -> bool {
        let Some(&slot) = self.index.get(id) else {
            return false;
        };
        if self.tail != Some(slot) {
            self.unlink(slot);
            self.link_tail(slot);
        }
        true
    }

    fn touch_and_get(&mut self, id: &str) -> Option<Arc<String>> {
        let &slot = self.index.get(id)?;
        if self.tail != Some(slot) {
            self.unlink(slot);
            self.link_tail(slot);
        }
        self.nodes
            .get(slot)
            .and_then(Option::as_ref)
            .map(|node| Arc::clone(&node.value))
    }

    fn insert_back(&mut self, id: String, value: Arc<String>) {
        let slot = self.alloc_slot(LruNode {
            id: id.clone(),
            value,
            prev: None,
            next: None,
        });
        self.index.insert(id, slot);
        self.link_tail(slot);
    }

    fn push_front(&mut self, id: String, value: Arc<String>) {
        let slot = self.alloc_slot(LruNode {
            id: id.clone(),
            value,
            prev: None,
            next: None,
        });
        self.index.insert(id, slot);
        self.link_head(slot);
    }

    fn pop_front(&mut self) -> Option<(String, Arc<String>)> {
        let slot = self.head?;
        self.unlink(slot);
        let node = self.nodes.get_mut(slot).and_then(Option::take)?;
        self.index.remove(&node.id);
        self.free.push(slot);
        Some((node.id, node.value))
    }

    fn iter_oldest_first(&self) -> impl Iterator<Item = (&str, &Arc<String>)> {
        let mut cursor = self.head;
        std::iter::from_fn(move || {
            let slot = cursor?;
            let node = self.nodes.get(slot).and_then(Option::as_ref)?;
            cursor = node.next;
            Some((node.id.as_str(), &node.value))
        })
    }

    #[cfg(test)]
    fn keys(&self) -> impl Iterator<Item = &String> {
        let mut cursor = self.head;
        std::iter::from_fn(move || {
            let slot = cursor?;
            let node = self.nodes.get(slot).and_then(Option::as_ref)?;
            cursor = node.next;
            Some(&node.id)
        })
    }

    fn drain_oldest_first(&mut self) -> Vec<(String, Arc<String>)> {
        let mut drained = Vec::with_capacity(self.len());
        while let Some(pair) = self.pop_front() {
            drained.push(pair);
        }
        self.nodes.clear();
        self.free.clear();
        drained
    }

    fn retain_by_id(&mut self, mut keep: impl FnMut(&str, &Arc<String>) -> bool) {
        let mut cursor = self.head;
        while let Some(slot) = cursor {
            let (next, should_keep) = match self.nodes.get(slot).and_then(Option::as_ref) {
                Some(node) => (node.next, keep(node.id.as_str(), &node.value)),
                None => break,
            };
            if !should_keep {
                self.unlink(slot);
                if let Some(node) = self.nodes.get_mut(slot).and_then(Option::take) {
                    self.index.remove(&node.id);
                    self.free.push(slot);
                }
            }
            cursor = next;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResidentStringMeta {
    pub utf16_len: usize,
    pub weighted_chars: usize,
    pub may_have_reply_language_directive_or_note: bool,
}

impl ResidentStringMeta {
    fn of(text: &str) -> Self {
        let utf16_len = if text.is_ascii() {
            text.len()
        } else {
            text.encode_utf16().count()
        };
        let weighted_chars = crate::compaction::compaction::weighted_chars(text);
        let trimmed = text.trim();
        let may_have_reply_language_directive_or_note = text.contains("Reply language: ")
            || text.contains('<')
            || text.contains("```")
            || (!trimmed.contains('\n') && trimmed.len() <= 480);
        Self {
            utf16_len,
            weighted_chars,
            may_have_reply_language_directive_or_note,
        }
    }
}

struct ResidentStoreInner {
    // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream keeps plain strings; the port
    // shares each text behind an Arc so a spill can write it outside the store lock while it stays
    // resident for concurrent readers. Same texts.
    strings: ResidentLruMap,
    bytes: usize,
    evicted_count: usize,
    evicted_bytes: usize,
    /// Lightweight per-hash metadata captured when a string is externalized so token estimates and
    /// reply-language scans do not have to re-read spilled `.blob` files from disk.
    meta: HashMap<String, ResidentStringMeta>,
    /// Ids whose blob file this store wrote, or found already written, in `spilled_dir`. Reset
    /// with the directory: by `clear`, `release_blobs`, a different resolved directory, or a
    /// directory that no longer exists when a spill or absorb starts.
    spilled: HashSet<String>,
    spilled_dir: Option<String>,
    /// Moved by every reset of the store or its blob directory; a `SpillTicket` from before a move
    /// no longer spills.
    epoch: u64,
}

/// What a spill started later must still find: the store's epoch and blob directory when the
/// ticket was taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillTicket {
    epoch: u64,
    dir: Option<String>,
}

/// Distinguishes concurrent writers' temp files: a spill writes outside the store lock, so it can
/// race the budget eviction (or another store on the same directory) for the same id.
static BLOB_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) type SpillWriteHook = Box<dyn FnMut(&str)>;

#[cfg(test)]
thread_local! {
    /// Runs on the spilling thread before each blob file a spill writes, outside every store lock,
    /// with the id about to be written.
    pub(crate) static BEFORE_SPILL_WRITE: std::cell::RefCell<Option<SpillWriteHook>> =
        const { std::cell::RefCell::new(None) };
}

impl std::fmt::Debug for ResidentStringStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResidentStringStore")
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl Default for ResidentStringStore {
    fn default() -> Self {
        Self::new(ResidentStringStoreOptions::default())
    }
}

#[derive(Clone, Default)]
pub struct ResidentStringStoreOptions {
    pub max_bytes: Option<usize>,
    pub blobs_dir: Option<BlobsDirProvider>,
}

impl ResidentStringStore {
    pub fn new(options: ResidentStringStoreOptions) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ResidentStoreInner {
                strings: ResidentLruMap::new(),
                bytes: 0,
                evicted_count: 0,
                evicted_bytes: 0,
                meta: HashMap::new(),
                spilled: HashSet::new(),
                spilled_dir: None,
                epoch: 0,
            })),
            spill_lock: Arc::new(Mutex::new(())),
            max_bytes: options
                .max_bytes
                .unwrap_or(DEFAULT_RESIDENT_STRING_BUDGET_BYTES),
            blobs_dir: options.blobs_dir,
        }
    }

    pub fn configure_blobs_dir(&mut self, provider: Option<BlobsDirProvider>) {
        self.blobs_dir = provider;
    }

    pub fn clear(&self) {
        let _spilling = self.lock_spill();
        let dir = self.resolved_blobs_dir();
        self.reset_in_memory();
        if let Some(dir) = dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    pub fn clear_in_memory(&self) {
        let _spilling = self.lock_spill();
        self.reset_in_memory();
    }

    fn reset_in_memory(&self) {
        let mut inner = self.inner.lock().expect("resident store lock");
        inner.strings = ResidentLruMap::new();
        inner.bytes = 0;
        inner.evicted_count = 0;
        inner.evicted_bytes = 0;
        inner.meta.clear();
        forget_spilled(&mut inner);
    }

    /// The blob directory is going away (or no longer belongs to this store's session): forget
    /// which ids it holds, make every outstanding `SpillTicket` stale, and remove `remove` when
    /// given. Waits for a running spill, so the removal never races its writes.
    pub fn release_blobs(&self, remove: Option<&str>) {
        let _spilling = self.lock_spill();
        forget_spilled(&mut self.inner.lock().expect("resident store lock"));
        if let Some(dir) = remove {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn lock_spill(&self) -> MutexGuard<'_, ()> {
        self.spill_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The state `spill_resident_with_ticket` checks before it writes anything.
    pub fn spill_ticket(&self) -> SpillTicket {
        let dir = self.resolved_blobs_dir();
        let inner = self.inner.lock().expect("resident store lock");
        SpillTicket {
            epoch: inner.epoch,
            dir,
        }
    }

    /// Spill every resident string to the backing directory, keeping the backing for hydration.
    pub fn spill_resident(&self) {
        self.spill(None);
    }

    /// `spill_resident`, unless the store was cleared, its blob directory released, or the
    /// directory changed since `ticket` was taken; then nothing is spilled and this returns false.
    pub fn spill_resident_with_ticket(&self, ticket: &SpillTicket) -> bool {
        self.spill(Some(ticket))
    }

    // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream deletes every resident entry
    // after writing its blob (writeFileSync skips nothing). The port takes the batch under the
    // store lock, writes it outside that lock (creating the directory once, and skipping ids it
    // already wrote to this directory, which upstream rewrites in place), then drops the written
    // strings from the map in one pass. Until its blob is written a string stays resident, so a
    // concurrent read still resolves it; a failed write leaves it resident in the same relative
    // order as before. Each written or already-written string counts as evicted once, as before.
    fn spill(&self, ticket: Option<&SpillTicket>) -> bool {
        let _spilling = self.lock_spill();
        let dir = self.resolved_blobs_dir();
        let mut inner = self.inner.lock().expect("resident store lock");
        if let Some(ticket) = ticket
            && (ticket.epoch != inner.epoch || ticket.dir != dir)
        {
            return false;
        }
        let Some(dir) = dir else {
            return true;
        };
        validate_spilled(&mut inner, &dir);
        let pending: Vec<(String, Option<Arc<String>>)> = inner
            .strings
            .iter_oldest_first()
            .map(|(id, text)| {
                let on_disk = inner.spilled.contains(id);
                (id.to_owned(), (!on_disk).then(|| Arc::clone(text)))
            })
            .collect();
        drop(inner);
        if pending.is_empty() {
            return true;
        }
        let dir_ready =
            pending.iter().all(|(_, text)| text.is_none()) || std::fs::create_dir_all(&dir).is_ok();
        let mut written: HashSet<String> = HashSet::with_capacity(pending.len());
        let mut newly_written: Vec<String> = Vec::new();
        for (id, text) in pending {
            match text {
                None => {
                    written.insert(id);
                }
                Some(text) => {
                    #[cfg(test)]
                    BEFORE_SPILL_WRITE.with(|slot| {
                        if let Some(hook) = slot.borrow_mut().as_mut() {
                            hook(id.as_str());
                        }
                    });
                    if dir_ready && write_blob_file(&dir, &id, &text) {
                        newly_written.push(id.clone());
                        written.insert(id);
                    }
                }
            }
        }
        let mut inner = self.inner.lock().expect("resident store lock");
        if inner.spilled_dir.as_deref() == Some(dir.as_str()) {
            inner.spilled.extend(newly_written);
        }
        let ResidentStoreInner {
            strings,
            bytes,
            evicted_count,
            evicted_bytes,
            ..
        } = &mut *inner;
        strings.retain_by_id(|id, text| {
            if !written.contains(id) {
                return true;
            }
            *bytes = bytes.saturating_sub(text.len());
            *evicted_count += 1;
            *evicted_bytes += text.len();
            false
        });
        true
    }

    /// Moves every string held by `other` into this store (oldest first, as if each were externalized
    /// here in that order), then applies this store's budget once. `other` is left empty.
    pub fn absorb(&self, other: &ResidentStringStore) {
        if Arc::ptr_eq(&self.inner, &other.inner) {
            return;
        }
        let (drained, drained_meta) = {
            let mut source = other.inner.lock().expect("resident store lock");
            source.bytes = 0;
            (
                source.strings.drain_oldest_first(),
                std::mem::take(&mut source.meta),
            )
        };
        let dir = self.resolved_blobs_dir();
        let mut inner = self.inner.lock().expect("resident store lock");
        inner.meta.extend(drained_meta);
        if let Some(dir) = dir.as_deref() {
            validate_spilled(&mut inner, dir);
        }
        for (id, text) in drained {
            if inner.strings.touch(&id) {
                continue;
            }
            // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream makes the string resident
            // again and its next spill rewrites the blob; a string whose blob this store already
            // wrote to the current directory stays on disk, counted as evicted as that spill would.
            if dir.is_some() && inner.spilled.contains(&id) {
                inner.evicted_count += 1;
                inner.evicted_bytes += text.len();
                continue;
            }
            inner.bytes += text.len();
            inner.strings.insert_back(id, text);
        }
        self.enforce_budget(&mut inner);
    }

    pub(crate) fn string_meta(&self, id: &str) -> Option<ResidentStringMeta> {
        let inner = self.inner.lock().expect("resident store lock");
        inner.meta.get(id).copied()
    }

    pub fn stats(&self) -> ResidentStoreStats {
        let inner = self.inner.lock().expect("resident store lock");
        ResidentStoreStats {
            blob_count: inner.strings.len(),
            blob_bytes: inner.bytes,
            evicted_count: inner.evicted_count,
            evicted_bytes: inner.evicted_bytes,
        }
    }

    pub fn resolved_blobs_dir(&self) -> Option<String> {
        self.blobs_dir.as_ref().and_then(|provider| provider())
    }

    pub fn externalize(&self, value: &Value) -> Value {
        if !contains_string(value, &|text| text.len() >= RESIDENT_STRING_MIN_BYTES) {
            return value.clone();
        }
        transform_json(value, &|text| Value::String(self.externalize_string(text)))
    }

    /// PERF-DIVERGENCE(senpi session-resident-store.ts): upstream externalizes by building a new object; this takes the value by move and rewrites large strings in place, avoiding a deep clone of every appended entry. The resulting value is identical.
    pub fn externalize_owned(&self, mut value: Value) -> Value {
        if contains_string(&value, &|text| text.len() >= RESIDENT_STRING_MIN_BYTES) {
            self.externalize_in_place(&mut value);
        }
        value
    }

    pub fn materialize(&self, value: &Value) -> Value {
        self.materialize_with(value, None)
    }

    /// PERF-DIVERGENCE(senpi session-resident-store.ts): upstream hands back the same object when nothing needs materializing; this borrows instead of deep-cloning in that case, so persisting an entry does not copy it. The value seen by callers is identical.
    pub fn materialize_cow<'a>(&self, value: &'a Value) -> Cow<'a, Value> {
        if !contains_resident_token(value) {
            return Cow::Borrowed(value);
        }
        Cow::Owned(self.materialize(value))
    }

    pub fn materialize_with(
        &self,
        value: &Value,
        on_missing: Option<MissingStringCallback<'_>>,
    ) -> Value {
        if !contains_resident_token(value) {
            return value.clone();
        }
        transform_json(value, &|text| match unpack_json(text) {
            Some(unpacked) => self.materialize_with(&unpacked, on_missing),
            None => Value::String(self.materialize_string(text, on_missing)),
        })
    }

    pub fn externalize_in_place(&self, value: &mut Value) {
        self.externalize_in_place_with_min(value, RESIDENT_STRING_MIN_BYTES);
    }

    pub fn externalize_in_place_with_min(&self, value: &mut Value, min_bytes: usize) {
        mutate_strings_in_place(value, &|text| {
            self.externalize_string_owned_in_place(text, min_bytes);
        });
    }

    pub fn materialize_in_place(&self, value: &mut Value) {
        self.materialize_in_place_with(value, None);
    }

    pub fn materialize_in_place_with(
        &self,
        value: &mut Value,
        on_missing: Option<MissingStringCallback<'_>>,
    ) {
        mutate_strings_in_place(value, &|text| {
            if text.starts_with(RESIDENT_STRING_PREFIX) {
                *text = self.materialize_string(text, on_missing);
            }
        });
    }

    fn externalize_string_owned_in_place(&self, text: &mut String, min_bytes: usize) {
        if text.len() < min_bytes || text.starts_with(RESIDENT_STRING_PREFIX) {
            return;
        }
        let id = content_hash(text);
        let token = format!("{RESIDENT_STRING_PREFIX}{id}");
        let owned = std::mem::replace(text, token);
        let mut inner = self.inner.lock().expect("resident store lock");
        if inner.strings.touch(&id) {
            return;
        }
        inner
            .meta
            .entry(id.clone())
            .or_insert_with(|| ResidentStringMeta::of(&owned));
        inner.bytes += owned.len();
        inner.strings.insert_back(id, Arc::new(owned));
        self.enforce_budget(&mut inner);
    }

    pub fn externalize_string(&self, text: &str) -> String {
        if text.len() < RESIDENT_STRING_MIN_BYTES || text.starts_with(RESIDENT_STRING_PREFIX) {
            return text.to_owned();
        }
        let id = content_hash(text);
        let token = format!("{RESIDENT_STRING_PREFIX}{id}");
        let mut inner = self.inner.lock().expect("resident store lock");
        // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream's Map delete+set is O(1); our
        // intrusive LRU moves hits to the tail in O(1) without copying key/text. Same LRU order and
        // stored text (the id is the content hash).
        if inner.strings.touch(&id) {
            return token;
        }
        inner
            .meta
            .entry(id.clone())
            .or_insert_with(|| ResidentStringMeta::of(text));
        inner.strings.insert_back(id, Arc::new(text.to_owned()));
        inner.bytes += text.len();
        self.enforce_budget(&mut inner);
        token
    }

    pub fn materialize_string(
        &self,
        text: &str,
        on_missing: Option<MissingStringCallback<'_>>,
    ) -> String {
        let Some(id) = text.strip_prefix(RESIDENT_STRING_PREFIX) else {
            return text.to_owned();
        };
        {
            let mut inner = self.inner.lock().expect("resident store lock");
            // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream's Map delete+set is O(1);
            // our intrusive LRU moves hits to the tail in O(1). Same LRU order and returned text.
            if let Some(resident) = inner.strings.touch_and_get(id) {
                return resident.as_ref().clone();
            }
        }
        if let Some(hydrated) = self.read_blob(id) {
            return hydrated;
        }
        on_missing
            .and_then(|callback| callback(id))
            .unwrap_or_else(|| text.to_owned())
    }

    fn enforce_budget(&self, inner: &mut ResidentStoreInner) {
        while inner.bytes > self.max_bytes && !inner.strings.is_empty() {
            // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream deletes the oldest Map key
            // after writing it; we pop the head of the O(1) intrusive LRU and push it back to the
            // front only if the write fails. Eviction order and byte accounting are identical.
            let Some((oldest_id, oldest)) = inner.strings.pop_front() else {
                return;
            };
            if !self.write_blob(&oldest_id, &oldest, inner) {
                inner.strings.push_front(oldest_id, oldest);
                return;
            }
            inner.bytes = inner.bytes.saturating_sub(oldest.len());
        }
    }

    fn write_blob(&self, id: &str, text: &str, inner: &mut ResidentStoreInner) -> bool {
        let Some(dir) = self.resolved_blobs_dir() else {
            return false;
        };
        // Before the directory is created again: ids spilled into a removed directory must not
        // count as written once it exists anew.
        validate_spilled(inner, &dir);
        if std::fs::create_dir_all(&dir).is_err() || !write_blob_file(&dir, id, text) {
            return false;
        }
        if inner.spilled_dir.as_deref() == Some(dir.as_str()) {
            inner.spilled.insert(id.to_owned());
        }
        inner.evicted_count += 1;
        inner.evicted_bytes += text.len();
        true
    }

    fn read_blob(&self, id: &str) -> Option<String> {
        let dir = self.resolved_blobs_dir()?;
        let file = Path::new(&dir).join(format!("{id}.blob"));
        if let Ok(content) = std::fs::read_to_string(&file)
            && let Ok(parsed) = serde_json::from_str::<Value>(&content)
            && let Some(text) = parsed.get("text").and_then(Value::as_str)
        {
            return Some(text.to_owned());
        }
        let _ = std::fs::remove_file(&file);
        // The next spill of this id must write it again.
        self.inner
            .lock()
            .expect("resident store lock")
            .spilled
            .remove(id);
        None
    }
}

/// Starts tracking `dir` afresh unless the ids tracked are for `dir` and it still exists.
fn validate_spilled(inner: &mut ResidentStoreInner, dir: &str) {
    if inner.spilled_dir.as_deref() != Some(dir) || !Path::new(dir).is_dir() {
        inner.spilled.clear();
        inner.spilled_dir = Some(dir.to_owned());
    }
}

fn forget_spilled(inner: &mut ResidentStoreInner) {
    inner.spilled = HashSet::new();
    inner.spilled_dir = None;
    inner.epoch += 1;
}

/// Write one blob file into an existing `dir` unless it is already there.
fn write_blob_file(dir: &str, id: &str, text: &str) -> bool {
    let final_path = Path::new(dir).join(format!("{id}.blob"));
    if final_path.exists() {
        return true;
    }
    let sequence = BLOB_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp_path = Path::new(dir).join(format!("{id}.{sequence}.blob.tmp"));
    let envelope = serde_json::json!({ "v": 1, "text": text });
    let Ok(serialized) = serde_json::to_string(&envelope) else {
        return false;
    };
    if std::fs::write(&temp_path, serialized).is_err()
        || maho_support::rename_over(&temp_path, &final_path).is_err()
    {
        let _ = std::fs::remove_file(&temp_path);
        return false;
    }
    true
}

/// Every string of `session_file` a resident token can stand for, by content hash: the session file
/// is the authority for the text of a token whose blob went with its directory. Empty when the
/// file cannot be read.
pub fn resident_strings_in_file(session_file: &str) -> HashMap<String, String> {
    let mut strings = HashMap::new();
    let Ok(file) = std::fs::File::open(session_file) else {
        return strings;
    };
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        visit_strings(&entry, &mut |text| {
            if text.len() >= SMALLEST_RESIDENT_STRING_BYTES
                && !text.starts_with(RESIDENT_STRING_PREFIX)
            {
                strings
                    .entry(content_hash(text))
                    .or_insert_with(|| text.to_owned());
            }
        });
    }
    strings
}

/// DIVERGENCE(senpi session-resident-store.ts): senpi leaves a token whose text is gone for the
/// caller's recovery, and a caller with none passes it on as text: into a provider request, a
/// summary prompt, a handoff brief. A reader calls this after its own recovery: every token left
/// becomes `LOST_RESIDENT_TEXT`, and an image whose data was lost becomes a text block, since a
/// provider rejects the placeholder as image data.
pub fn replace_unresolved_tokens(value: &mut Value) {
    if contains_resident_token(value) {
        replace_lost(value);
    }
}

fn replace_lost(value: &mut Value) {
    let lost_image = value.get("type").and_then(Value::as_str) == Some("image")
        && value
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(|data| data.starts_with(RESIDENT_STRING_PREFIX));
    if lost_image {
        *value = serde_json::json!({ "type": "text", "text": LOST_RESIDENT_TEXT });
        return;
    }
    match value {
        Value::String(text) if text.starts_with(RESIDENT_STRING_PREFIX) => {
            *text = LOST_RESIDENT_TEXT.to_owned();
        }
        Value::Array(items) => items.iter_mut().for_each(replace_lost),
        Value::Object(object) => object.values_mut().for_each(replace_lost),
        _ => {}
    }
}

fn visit_strings(value: &Value, visit: &mut dyn FnMut(&str)) {
    match value {
        Value::String(text) => visit(text),
        Value::Array(items) => {
            for item in items {
                visit_strings(item, visit);
            }
        }
        Value::Object(object) => {
            for item in object.values() {
                visit_strings(item, visit);
            }
        }
        _ => {}
    }
}

fn content_hash(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

fn contains_string(value: &Value, predicate: &dyn Fn(&str) -> bool) -> bool {
    match value {
        Value::String(text) => predicate(text),
        Value::Array(items) => items.iter().any(|item| contains_string(item, predicate)),
        Value::Object(object) => object.values().any(|item| contains_string(item, predicate)),
        _ => false,
    }
}

/// Replaces the object and array fields of a `message` entry's message, and a `custom` entry's
/// `data`, with one string of their JSON each. A parsed JSON tree costs several times its text (a
/// separate allocation for every key, string and map), which old entries pay without being read.
/// The packed string starts with `RESIDENT_STRING_PREFIX`, so readers treat it as any other
/// resident token; every `materialize` path restores the value, tokens inside it included.
///
/// Left whole: short scalar fields (`role`, `toolName`, ...), which resident readers compare; user
/// messages, whose content the session brief is read from; and ownership entries, which every write
/// is checked against.
pub(crate) fn pack_entry(entry: &mut Value) {
    match entry.get("type").and_then(Value::as_str) {
        Some("message") => {
            let Some(message) = entry.get_mut("message").and_then(Value::as_object_mut) else {
                return;
            };
            if message.get("role").and_then(Value::as_str) != Some("user") {
                message.values_mut().for_each(pack_json);
            }
        }
        Some("custom") => {
            let custom_type = entry.get("customType").and_then(Value::as_str);
            if crate::session_move::ownership::is_ownership_entry_type(custom_type) {
                return;
            }
            if let Some(data) = entry.get_mut("data") {
                pack_json(data);
            }
        }
        _ => {}
    }
}

/// Restores what `pack_entry` packed; other resident tokens stay.
pub(crate) fn unpack_entry(entry: &mut Value) {
    if let Some(message) = entry.get_mut("message").and_then(Value::as_object_mut) {
        message.values_mut().for_each(unpack_in_place);
    }
    if let Some(data) = entry.get_mut("data") {
        unpack_in_place(data);
    }
}

/// `entry` as it was before `pack_entry`, borrowed when nothing in it is packed.
pub(crate) fn unpacked_entry(entry: &Value) -> Cow<'_, Value> {
    let is_packed = |value: &Value| {
        value
            .as_str()
            .is_some_and(|text| packed_json(text).is_some())
    };
    let packed = entry.get("data").is_some_and(is_packed)
        || entry
            .get("message")
            .and_then(Value::as_object)
            .is_some_and(|message| message.values().any(is_packed));
    if !packed {
        return Cow::Borrowed(entry);
    }
    let mut entry = entry.clone();
    unpack_entry(&mut entry);
    Cow::Owned(entry)
}

/// `entry` with the packed message fields named in `fields` restored and every other packed value
/// left as its token; borrowed when none of them is packed.
pub(crate) fn with_unpacked_fields<'a>(entry: &'a Value, fields: &[&str]) -> Cow<'a, Value> {
    let mut entry = Cow::Borrowed(entry);
    for field in fields {
        let unpacked = entry
            .get("message")
            .and_then(|message| message.get(field))
            .and_then(Value::as_str)
            .and_then(unpack_json);
        if let Some(unpacked) = unpacked {
            entry.to_mut()["message"][*field] = unpacked;
        }
    }
    entry
}

fn pack_json(value: &mut Value) {
    let filled = match value {
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
        _ => false,
    };
    if filled {
        *value = Value::String(format!("{RESIDENT_STRING_PREFIX}{PACKED_JSON_MARK}{value}"));
    }
}

fn unpack_in_place(value: &mut Value) {
    if let Some(unpacked) = value.as_str().and_then(unpack_json) {
        *value = unpacked;
    }
}

fn packed_json(text: &str) -> Option<&str> {
    text.strip_prefix(RESIDENT_STRING_PREFIX)?
        .strip_prefix(PACKED_JSON_MARK)
}

pub(crate) fn unpack_value_if_packed(value: &Value) -> Cow<'_, Value> {
    match value.as_str().and_then(unpack_json) {
        Some(unpacked) => Cow::Owned(unpacked),
        None => Cow::Borrowed(value),
    }
}

fn unpack_json(text: &str) -> Option<Value> {
    serde_json::from_str(packed_json(text)?).ok()
}

fn transform_json(value: &Value, transform: &dyn Fn(&str) -> Value) -> Value {
    match value {
        Value::String(text) => transform(text),
        Value::Number(number) => {
            if number.as_f64().map(f64::is_finite).unwrap_or(false) {
                value.clone()
            } else {
                Value::Null
            }
        }
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| transform_json(item, transform))
                .collect(),
        ),
        Value::Object(object) => {
            let mut transformed = Map::new();
            for (key, item) in object {
                transformed.insert(key.clone(), transform_json(item, transform));
            }
            Value::Object(transformed)
        }
    }
}

fn mutate_strings_in_place(value: &mut Value, transform: &dyn Fn(&mut String)) {
    match value {
        Value::String(text) => transform(text),
        Value::Array(items) => {
            for item in items.iter_mut() {
                mutate_strings_in_place(item, transform);
            }
        }
        Value::Object(object) => {
            // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream rebuilds the object; we walk values_mut directly instead of cloning every key and re-looking it up. Key order and values are identical.
            for item in object.values_mut() {
                mutate_strings_in_place(item, transform);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: usize = 1024;

    #[test]
    fn absorb_moves_strings_in_order_and_applies_the_budget() {
        let staging = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let first = staging.externalize_string(&"a".repeat(40 * KB));
        let second = staging.externalize_string(&"b".repeat(40 * KB));
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        store.absorb(&staging);
        assert_eq!(staging.stats().blob_count, 0);
        assert_eq!(staging.stats().blob_bytes, 0);
        assert_eq!(store.stats().blob_bytes, 80 * KB);
        assert_eq!(store.materialize_string(&first, None), "a".repeat(40 * KB));
        assert_eq!(store.materialize_string(&second, None), "b".repeat(40 * KB));
    }

    fn blob_files(dir: &str) -> Vec<String> {
        let mut files: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
    }

    #[test]
    fn round_trips_large_strings_without_a_backing_directory() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "a".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        assert_ne!(token, Value::from(text.clone()));
        assert_eq!(store.materialize(&token), Value::from(text));
    }

    #[test]
    fn never_evicts_without_a_recoverable_backing_directory() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(64 * KB),
            ..Default::default()
        });
        let first = store.externalize(&Value::from("x".repeat(40 * KB)));
        let second = store.externalize(&Value::from("y".repeat(40 * KB)));
        assert_eq!(store.materialize(&first), Value::from("x".repeat(40 * KB)));
        assert_eq!(store.materialize(&second), Value::from("y".repeat(40 * KB)));
        assert_eq!(store.stats().evicted_count, 0);
    }

    #[test]
    fn evicts_to_disk_over_budget_and_hydrates_transparently() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blobs = tmp.path().join("blobs").to_string_lossy().into_owned();
        let dir = blobs.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(96 * KB),
            blobs_dir: Some(Arc::new(move || Some(dir.clone()))),
        });
        let texts: Vec<String> = ["a", "b", "c"].iter().map(|c| c.repeat(40 * KB)).collect();
        let tokens: Vec<Value> = texts
            .iter()
            .map(|text| store.externalize(&Value::from(text.clone())))
            .collect();
        let stats = store.stats();
        assert!(stats.evicted_count > 0);
        assert!(stats.blob_bytes <= 96 * KB);
        assert!(
            blob_files(&blobs)
                .iter()
                .any(|file| file.ends_with(".blob"))
        );
        for (index, token) in tokens.iter().enumerate() {
            assert_eq!(store.materialize(token), Value::from(texts[index].clone()));
        }
        assert!(store.stats().blob_bytes <= 96 * KB);
    }

    #[test]
    fn keeps_recently_used_strings_resident_and_evicts_the_oldest_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(80 * KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let old_text = "o".repeat(40 * KB);
        let old_token = store.externalize(&Value::from(old_text.clone()));
        store.externalize(&Value::from("n".repeat(40 * KB)));
        assert_eq!(store.materialize(&old_token), Value::from(old_text.clone()));
        store.externalize(&Value::from("t".repeat(40 * KB)));
        assert_eq!(store.materialize(&old_token), Value::from(old_text));
    }

    #[test]
    fn evict_hydrate_and_re_externalize_adds_no_blob_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "h".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        let blob_files_after_eviction = blob_files(&dir).len();
        let evictions_after_first = store.stats().evicted_count;
        let hydrated = store.materialize(&token);
        let re_token = store.externalize(&hydrated);
        assert_eq!(re_token, token);
        assert_eq!(blob_files(&dir).len(), blob_files_after_eviction);
        assert_eq!(store.stats().evicted_count, evictions_after_first + 1);
    }

    #[test]
    fn stores_sharing_one_backing_directory_never_hydrate_each_others_text() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let dir_a = dir.clone();
        let dir_b = dir.clone();
        let store_a = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(dir_a.clone()))),
        });
        let store_b = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(dir_b.clone()))),
        });
        let text_a = "a".repeat(40 * KB);
        let text_b = "b".repeat(40 * KB);
        let token_a = store_a.externalize(&Value::from(text_a.clone()));
        let token_b = store_b.externalize(&Value::from(text_b.clone()));
        assert_eq!(store_a.materialize(&token_a), Value::from(text_a));
        assert_eq!(store_b.materialize(&token_b), Value::from(text_b));
    }

    #[test]
    fn keeps_strings_resident_when_the_backing_directory_is_unwritable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "not a directory").expect("write");
        let unwritable = blocker.join("blobs").to_string_lossy().into_owned();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(unwritable.clone()))),
        });
        let text = "k".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        assert_eq!(store.materialize(&token), Value::from(text));
        assert_eq!(store.stats().blob_bytes, 40 * KB);
    }

    #[test]
    fn spills_resident_strings_to_the_backing_and_keeps_it_for_hydration() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "s".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        store.spill_resident();
        assert_eq!(store.stats().blob_count, 0);
        assert_eq!(store.stats().blob_bytes, 0);
        assert_eq!(store.materialize(&token), Value::from(text));
        assert_eq!(blob_files(&dir).len(), 1);
    }

    #[test]
    fn hydrates_readable_but_corrupt_blobs_by_falling_back_to_the_caller() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "c".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        let id = token
            .as_str()
            .unwrap_or_default()
            .trim_start_matches(RESIDENT_STRING_PREFIX)
            .to_owned();
        std::fs::write(std::path::Path::new(&dir).join(format!("{id}.blob")), "{}").expect("write");
        let recovered = store.materialize_with(&token, Some(&|_| Some(text.clone())));
        assert_eq!(recovered, Value::from(text));
    }

    #[test]
    fn re_externalizing_a_spilled_string_makes_it_resident_again_with_the_same_token() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "r".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        store.spill_resident();
        let hydrated = store.materialize(&token);
        assert_eq!(store.externalize(&hydrated), token);
        assert_eq!(store.stats().blob_count, 1);
    }

    #[test]
    fn a_corrupt_blob_is_removed_on_read_so_the_next_eviction_rewrites_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "z".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        let id = token
            .as_str()
            .unwrap_or_default()
            .trim_start_matches(RESIDENT_STRING_PREFIX)
            .to_owned();
        let file = std::path::Path::new(&dir).join(format!("{id}.blob"));
        std::fs::write(&file, "garbage").expect("write");
        assert!(
            store
                .materialize_with(&token, Some(&|_| None))
                .as_str()
                .unwrap_or_default()
                .starts_with(RESIDENT_STRING_PREFIX)
        );
        assert!(!file.exists());
    }

    fn store_with_blobs(dir: &str) -> ResidentStringStore {
        let provider_dir = dir.to_owned();
        ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        })
    }

    /// Runs `action` and returns the ids of the blob files spills wrote meanwhile on this thread.
    fn spill_writes(action: impl FnOnce()) -> Vec<String> {
        let writes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = std::rc::Rc::clone(&writes);
        BEFORE_SPILL_WRITE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |id: &str| {
                sink.borrow_mut().push(id.to_owned())
            }));
        });
        action();
        BEFORE_SPILL_WRITE.with(|slot| slot.borrow_mut().take());
        writes.take()
    }

    #[test]
    fn strings_already_on_disk_are_neither_rewritten_nor_made_resident_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&dir);
        let text = "d".repeat(40 * KB);
        let token = store.externalize_string(&text);
        assert_eq!(spill_writes(|| store.spill_resident()).len(), 1);

        // A hydrated read re-externalized: resident again, already on disk.
        assert_eq!(store.externalize_string(&text), token);
        assert_eq!(store.stats().blob_count, 1);
        assert!(spill_writes(|| store.spill_resident()).is_empty());
        // The stats the rewrite-in-place spill produced: one more eviction of the same string.
        assert_eq!(
            store.stats(),
            ResidentStoreStats {
                blob_count: 0,
                blob_bytes: 0,
                evicted_count: 2,
                evicted_bytes: 2 * text.len(),
            }
        );

        // An idle release's tokenized copy absorbed: it stays on disk, counted as that spill would.
        let staging = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        assert_eq!(staging.externalize_string(&text), token);
        store.absorb(&staging);
        assert!(spill_writes(|| store.spill_resident()).is_empty());
        assert_eq!(
            store.stats(),
            ResidentStoreStats {
                blob_count: 0,
                blob_bytes: 0,
                evicted_count: 3,
                evicted_bytes: 3 * text.len(),
            }
        );
        assert_eq!(store.materialize_string(&token, None), text);
        assert_eq!(blob_files(&dir).len(), 1);
    }

    #[test]
    fn a_removed_blob_directory_or_a_corrupt_blob_is_written_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&dir);
        let text = "g".repeat(40 * KB);
        let token = store.externalize_string(&text);
        store.spill_resident();

        std::fs::remove_dir_all(&dir).expect("remove blobs");
        let staging = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        staging.externalize_string(&text);
        store.absorb(&staging);
        assert_eq!(
            store.stats().blob_count,
            1,
            "absorbed again: its blob is gone"
        );
        assert_eq!(spill_writes(|| store.spill_resident()).len(), 1);
        assert_eq!(store.materialize_string(&token, None), text);

        let id = token.trim_start_matches(RESIDENT_STRING_PREFIX).to_owned();
        std::fs::write(Path::new(&dir).join(format!("{id}.blob")), "garbage").expect("write");
        assert_eq!(store.materialize_string(&token, Some(&|_| None)), token);
        store.externalize_string(&text);
        assert_eq!(spill_writes(|| store.spill_resident()), vec![id]);
        assert_eq!(store.materialize_string(&token, None), text);
    }

    #[test]
    fn a_budget_eviction_into_a_removed_directory_forgets_the_ids_spilled_there() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(100 * KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let texts: Vec<String> = ["p", "q"].iter().map(|c| c.repeat(40 * KB)).collect();
        let tokens: Vec<String> = texts
            .iter()
            .map(|text| store.externalize_string(text))
            .collect();
        store.spill_resident();
        assert_eq!(store.stats().blob_count, 0);
        // Resident again, while their ids still count as spilled.
        for text in &texts {
            store.externalize_string(text);
        }
        assert_eq!(store.stats().blob_count, 2);

        std::fs::remove_dir_all(&dir).expect("remove blobs");
        let third = "r".repeat(40 * KB);
        let third_token = store.externalize_string(&third);
        assert_eq!(
            store.stats().blob_count,
            2,
            "the budget evicted the oldest string into a recreated directory"
        );
        store.spill_resident();

        let ids: Vec<String> = tokens
            .iter()
            .map(|token| token.trim_start_matches(RESIDENT_STRING_PREFIX).to_owned())
            .collect();
        let files = blob_files(&dir);
        for id in &ids {
            assert!(
                files.contains(&format!("{id}.blob")),
                "{id} was written again"
            );
        }
        for (token, text) in tokens.iter().zip(&texts) {
            assert_eq!(&store.materialize_string(token, Some(&|_| None)), text);
        }
        assert_eq!(store.materialize_string(&third_token, None), third);
    }

    #[test]
    fn a_spill_writes_outside_the_store_lock_and_keeps_each_string_readable_until_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&dir);
        let first = "1".repeat(40 * KB);
        let second = "2".repeat(40 * KB);
        let tokens = [
            store.externalize_string(&first),
            store.externalize_string(&second),
        ];
        let reader = store.clone();
        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = std::rc::Rc::clone(&reads);
        let texts = [first.clone(), second.clone()];
        let expected = tokens.clone();
        BEFORE_SPILL_WRITE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |id: &str| {
                assert!(
                    reader.inner.try_lock().is_ok(),
                    "the store lock is free while writing"
                );
                let index = expected
                    .iter()
                    .position(|token| token.ends_with(id))
                    .expect("a spilled token");
                assert_eq!(
                    reader.materialize_string(&expected[index], None),
                    texts[index]
                );
                seen.set(seen.get() + 1);
            }));
        });
        store.spill_resident();
        BEFORE_SPILL_WRITE.with(|slot| slot.borrow_mut().take());
        assert_eq!(reads.get(), 2);
        assert_eq!(store.stats().blob_count, 0);
        assert_eq!(store.materialize_string(&tokens[0], None), first);
        assert_eq!(store.materialize_string(&tokens[1], None), second);
    }

    #[test]
    fn a_failed_spill_write_keeps_the_strings_resident_in_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "not a directory").expect("write");
        let unwritable = blocker.join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&unwritable);
        let texts: Vec<String> = ["a", "b", "c"].iter().map(|c| c.repeat(40 * KB)).collect();
        let tokens: Vec<String> = texts.iter().map(|t| store.externalize_string(t)).collect();
        store.spill_resident();
        let inner = store.inner.lock().expect("resident store lock");
        let order: Vec<&str> = inner.strings.keys().map(String::as_str).collect();
        let expected: Vec<&str> = tokens
            .iter()
            .map(|token| token.trim_start_matches(RESIDENT_STRING_PREFIX))
            .collect();
        assert_eq!(order, expected);
        assert_eq!(inner.bytes, 3 * 40 * KB);
        assert_eq!(inner.evicted_count, 0);
    }

    #[test]
    fn a_ticket_taken_before_a_clear_or_a_blob_release_spills_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&dir);
        let text = "t".repeat(40 * KB);
        let token = store.externalize_string(&text);
        let ticket = store.spill_ticket();
        store.release_blobs(None);
        assert!(!store.spill_resident_with_ticket(&ticket));
        assert_eq!(store.stats().blob_count, 1);
        assert!(blob_files(&dir).is_empty());

        let ticket = store.spill_ticket();
        assert!(store.spill_resident_with_ticket(&ticket));
        assert_eq!(store.stats().blob_count, 0);

        // Released with its directory: the ids written there are forgotten and written again.
        store.release_blobs(Some(dir.as_str()));
        assert!(!Path::new(&dir).exists());
        store.externalize_string(&text);
        assert_eq!(spill_writes(|| store.spill_resident()).len(), 1);
        assert_eq!(store.materialize_string(&token, None), text);

        let ticket = store.spill_ticket();
        store.externalize_string(&"u".repeat(40 * KB));
        store.clear();
        assert!(!store.spill_resident_with_ticket(&ticket));
        assert!(!Path::new(&dir).exists());
    }

    #[test]
    fn leaves_strings_resident_on_spill_without_a_backing_directory() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "p".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        store.spill_resident();
        assert_eq!(store.materialize(&token), Value::from(text));
    }

    #[test]
    fn externalize_and_materialize_in_place_round_trip_runtime_state() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "m".repeat(40 * KB);
        let mut value = serde_json::json!({ "a": { "b": [text.clone()] }, "n": 1 });
        store.externalize_in_place(&mut value);
        assert!(
            value["a"]["b"][0]
                .as_str()
                .unwrap_or_default()
                .starts_with(RESIDENT_STRING_PREFIX)
        );
        store.materialize_in_place(&mut value);
        assert_eq!(value["a"]["b"][0], Value::from(text));
        assert_eq!(value["n"], 1);
    }

    #[test]
    fn removes_blob_files_on_clear() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        store.externalize(&Value::from("q".repeat(40 * KB)));
        assert!(!blob_files(&dir).is_empty());
        store.clear();
        assert!(!std::path::Path::new(&dir).exists());
        assert_eq!(store.stats(), ResidentStoreStats::default());
    }

    #[test]
    fn short_strings_and_already_resident_tokens_pass_through() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions::default());
        assert_eq!(
            store.externalize(&Value::from("small")),
            Value::from("small")
        );
        let token = format!("{RESIDENT_STRING_PREFIX}deadbeef");
        assert_eq!(
            store.externalize(&Value::from(token.clone())),
            Value::from(token)
        );
    }

    #[test]
    fn round_trips_surrogate_pairs_through_eviction() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "\u{1f600}".repeat(20 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        assert_eq!(store.materialize(&token), Value::from(text));
    }

    #[test]
    fn transforms_nested_structures_and_preserves_non_strings() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "n".repeat(40 * KB);
        let value = serde_json::json!({ "list": [text.clone(), 1, true, null], "inner": { "s": text.clone() } });
        let externalized = store.externalize(&value);
        let round_tripped = store.materialize(&externalized);
        assert_eq!(round_tripped, value);
    }

    #[test]
    fn a_lost_token_reads_back_from_the_session_file_or_as_lost_never_as_itself() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let text = "r".repeat(2 * KB);
        let session_file = tmp.path().join("session.jsonl");
        std::fs::write(
            &session_file,
            format!(
                "{}\n",
                serde_json::json!({ "type": "message", "message": { "content": text.clone() } })
            ),
        )
        .expect("session file");
        let staging = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let mut recovered =
            serde_json::json!({ "content": [{ "type": "text", "text": text.clone() }] });
        staging.externalize_in_place_with_min(&mut recovered, SMALLEST_RESIDENT_STRING_BYTES);
        let mut lost = serde_json::json!({ "content": [
            { "type": "image", "data": format!("{RESIDENT_STRING_PREFIX}gone"), "mimeType": "image/png" },
            { "type": "text", "text": format!("{RESIDENT_STRING_PREFIX}gone") },
        ] });
        // A store that never held either string: its blobs went with the session directory.
        let store = ResidentStringStore::new(ResidentStringStoreOptions::default());
        let persisted =
            resident_strings_in_file(session_file.to_str().expect("utf-8 session path"));
        let recover = |id: &str| persisted.get(id).cloned();
        for value in [&mut recovered, &mut lost] {
            store.materialize_in_place_with(value, Some(&recover));
            replace_unresolved_tokens(value);
        }
        assert_eq!(recovered["content"][0]["text"], Value::from(text));
        assert_eq!(
            lost["content"],
            serde_json::json!([
                { "type": "text", "text": LOST_RESIDENT_TEXT },
                { "type": "text", "text": LOST_RESIDENT_TEXT },
            ])
        );
    }

    #[test]
    fn lru_map_preserves_eviction_order_and_rollback_on_push_front() {
        let mut lru = ResidentLruMap::new();
        for key in ["a", "b", "c", "d"] {
            lru.insert_back(key.to_owned(), Arc::new(key.to_owned()));
        }
        assert!(lru.touch("b"));
        assert_eq!(
            lru.touch_and_get("a").as_deref().map(String::as_str),
            Some("a")
        );
        // Order should now be: c, d, b, a
        let (first_id, first_val) = lru.pop_front().expect("first");
        assert_eq!(first_id, "c");
        // Rollback puts it back at the front.
        lru.push_front(first_id, first_val);
        let order: Vec<String> = lru
            .iter_oldest_first()
            .map(|(id, _)| id.to_owned())
            .collect();
        assert_eq!(order, vec!["c", "d", "b", "a"]);
        lru.retain_by_id(|id, _| id != "d" && id != "a");
        let remaining: Vec<String> = lru
            .drain_oldest_first()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(remaining, vec!["c", "b"]);
        assert!(lru.is_empty());
    }

    #[test]
    fn bench_lru_eviction_before_indexmap_vs_after_intrusive() {
        use indexmap::IndexMap;
        use std::time::Instant;

        let total = 4_000usize;
        let cap = 1_000usize;
        let keys: Vec<String> = (0..total).map(|i| format!("k{i:06}")).collect();
        let val = Arc::new("v".to_owned());

        let t0 = Instant::now();
        let mut old_map: IndexMap<String, Arc<String>> = IndexMap::new();
        let mut old_evicted = Vec::with_capacity(total - cap);
        for (i, key) in keys.iter().enumerate() {
            if let Some(idx) = old_map.get_index_of(key) {
                let last = old_map.len() - 1;
                old_map.move_index(idx, last);
            } else {
                old_map.insert(key.clone(), Arc::clone(&val));
            }
            if i >= 2 && i % 5 == 0 {
                let touch_key = &keys[i - 2];
                if let Some(idx) = old_map.get_index_of(touch_key) {
                    let last = old_map.len() - 1;
                    old_map.move_index(idx, last);
                }
            }
            while old_map.len() > cap {
                let (evicted, _) = old_map.shift_remove_index(0).expect("evict");
                old_evicted.push(evicted);
            }
        }
        let before_us = t0.elapsed().as_micros();

        let t1 = Instant::now();
        let mut new_map = ResidentLruMap::new();
        let mut new_evicted = Vec::with_capacity(total - cap);
        for (i, key) in keys.iter().enumerate() {
            if !new_map.touch(key) {
                new_map.insert_back(key.clone(), Arc::clone(&val));
            }
            if i >= 2 && i % 5 == 0 {
                let _ = new_map.touch(&keys[i - 2]);
            }
            while new_map.len() > cap {
                let (evicted, _) = new_map.pop_front().expect("evict");
                new_evicted.push(evicted);
            }
        }
        let after_us = t1.elapsed().as_micros();

        assert_eq!(old_evicted, new_evicted);
        let old_rem: Vec<String> = old_map.into_keys().collect();
        let new_rem: Vec<String> = new_map
            .drain_oldest_first()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(old_rem, new_rem);
        eprintln!(
            "BENCH_LRU_EVICTION n={total} cap={cap} before_indexmap_us={before_us} after_intrusive_us={after_us}"
        );
    }
}
