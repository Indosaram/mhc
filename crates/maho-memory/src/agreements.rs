//! Standing agreements (`system/agreements.md`) and system-prompt projection.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-agreements.md`. The legacy store keeps one
//! Markdown block per agreement with a machine-readable metadata comment, and projects committed
//! `system/` blocks into the prompt verbatim while listing every other block by name only.
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

/// `system/` blocks that project into their own named slot instead of a nested section.
pub const SLOT_BLOCKS: [&str; 5] = [
    "persona.md",
    "identity.md",
    "human.md",
    "boundaries.md",
    "self-aware.md",
];

/// A projection failure that a caller must surface instead of silently dropping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionError(pub String);

impl fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProjectionError {}

/// One agreement entry parsed from `system/agreements.md`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agreement {
    /// `global` or `project`.
    pub scope: String,
    /// The agreement itself, in the person's words.
    pub text: String,
    /// Stable 12-hex id.
    pub id: String,
    /// Who recorded it; `agent` in every observed store, kept open.
    pub by: String,
    /// How many times the agreement has been broken.
    pub breaks: u32,
    /// First recording, `YYYY-MM-DD`.
    pub since: String,
    /// Most recent break, `YYYY-MM-DD`.
    pub last: String,
    /// `active` or `needs-human`; unknown values are preserved verbatim.
    pub status: String,
    /// Number of `agreement-event` lines after the entry's last acknowledgement.
    pub events: usize,
    /// The event and acknowledgement lines under the entry, in file order.
    pub history: Vec<HistoryLine>,
}

/// One comment line under an agreement entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryLine {
    /// `<!-- agreement-event: <key> -->`: one recorded break.
    Event(String),
    /// `<!-- agreement-ack: <date> -->`: the person reset the count on that date.
    Ack(String),
}

impl Agreement {
    /// Today's `needs-human` promotion rule: the agent may not continue past a breach.
    pub fn blocks_work(&self) -> bool {
        self.status.eq_ignore_ascii_case("needs-human")
            || self.status.eq_ignore_ascii_case("needs human")
    }

    /// A mismatch between the recorded break count and the event history.
    ///
    /// Reported, never repaired: `breaks` is authoritative for display and the events are history.
    pub fn history_mismatch(&self) -> Option<String> {
        let count = u32::try_from(self.events).unwrap_or(u32::MAX);
        (count != self.breaks).then(|| {
            format!(
                "agreement {}: records {} break(s) but has {} event line(s)",
                self.id, self.breaks, self.events
            )
        })
    }
}

/// The parsed contents of one `agreements.md` block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Agreements {
    /// Parsed entries, in file order.
    pub entries: Vec<Agreement>,
    /// The `description:` frontmatter value, when present.
    pub description: Option<String>,
    /// Lines that are neither frontmatter, an entry, nor an event comment.
    pub trailing: Vec<String>,
}

impl Agreements {
    /// Parse a whole `agreements.md` block.
    pub fn parse(source: &str) -> Self {
        let (description, body) = split_frontmatter(source);
        let mut entries: Vec<Agreement> = Vec::new();
        let mut trailing = Vec::new();
        for line in body.lines() {
            if let Some(event) = agreement_comment(line, "agreement-event:") {
                match entries.last_mut() {
                    Some(entry) if !event.is_empty() => {
                        entry.events += 1;
                        entry.history.push(HistoryLine::Event(event.to_owned()));
                    }
                    _ => trailing.push(line.to_owned()),
                }
                continue;
            }
            if let Some(date) = agreement_comment(line, "agreement-ack:") {
                match entries.last_mut() {
                    Some(entry) if !date.is_empty() => {
                        entry.events = 0;
                        entry.history.push(HistoryLine::Ack(date.to_owned()));
                    }
                    _ => trailing.push(line.to_owned()),
                }
                continue;
            }
            match parse_entry(line) {
                Some(entry) => entries.push(entry),
                None => {
                    if !line.trim().is_empty() {
                        trailing.push(line.to_owned());
                    }
                }
            }
        }
        Self {
            entries,
            description,
            trailing,
        }
    }

    /// Entries the agent must not walk past: `needs-human`.
    pub fn blocking(&self) -> impl Iterator<Item = &Agreement> {
        self.entries.iter().filter(|entry| entry.blocks_work())
    }

    /// Every break-count/history disagreement, in file order.
    pub fn mismatches(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter_map(Agreement::history_mismatch)
            .collect()
    }

    /// Render back to Markdown. Unchanged input round-trips byte-for-byte.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if let Some(description) = &self.description {
            out.push_str("---\n");
            out.push_str(&format!("description: {description}\n"));
            out.push_str("---\n");
        }
        for entry in &self.entries {
            // A person-added entry has no break yet, so it carries no `last` at all.
            let last = if entry.last.is_empty() {
                String::new()
            } else {
                format!("; last: {}", entry.last)
            };
            out.push_str(&format!(
                "- [{}] {} <!-- id: {}; by: {}; n: {}; since: {}{last}; status: {} -->\n",
                entry.scope,
                entry.text,
                entry.id,
                entry.by,
                entry.breaks,
                entry.since,
                entry.status
            ));
            for line in &entry.history {
                match line {
                    HistoryLine::Event(key) => {
                        out.push_str(&format!("<!-- agreement-event: {key} -->\n"));
                    }
                    HistoryLine::Ack(date) => {
                        out.push_str(&format!("<!-- agreement-ack: {date} -->\n"));
                    }
                }
            }
        }
        for line in &self.trailing {
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

/// Longest agreement text, in characters (the limit existing `system/agreements.md` entries were
/// written under).
pub const MAX_TEXT_CHARS: usize = 240;

/// The session entry announcing an agreement the facts lane promoted to `needs-human` (an
/// interface fact: old sessions carry it).
pub const FLAGGED_ENTRY: &str = "omo-memory:agreement-flagged";

/// Check and tidy an agreement text: one trimmed line, at most [`MAX_TEXT_CHARS`], no comment
/// markers that would break the entry's metadata comment.
pub fn validate_text(text: &str) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("the agreement text is empty".to_owned());
    }
    if trimmed.contains(['\n', '\r']) {
        return Err("the agreement text must be one line".to_owned());
    }
    if trimmed.contains("<!--") || trimmed.contains("-->") {
        return Err("the agreement text may not contain `<!--` or `-->`".to_owned());
    }
    if trimmed.chars().count() > MAX_TEXT_CHARS {
        return Err(format!(
            "the agreement text is longer than {MAX_TEXT_CHARS} characters"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Lowercase with whitespace collapsed: two texts that normalize alike are one agreement.
pub fn normalize_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The id of a new agreement: the first 12 hex digits of SHA-256 of its normalized text.
pub fn derive_id(text: &str) -> String {
    crate::store::sha256_hex(&normalize_text(text))
        .chars()
        .take(12)
        .collect()
}

/// The key of one recorded break, so a replayed extraction records it once.
pub fn event_key(id: &str, session_id: &str, message_id: &str) -> String {
    crate::store::sha256_hex(&format!("{id}\n{session_id}\n{message_id}"))
}

/// What an extraction asks for one agreement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentAction {
    New { applies: String, text: String },
    Reaffirm { id: String, text: Option<String> },
}

/// One accepted `record_agreement` line of a facts batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRecord {
    pub action: AgentAction,
    pub date: String,
    pub session_id: String,
    pub message_id: String,
}

impl AgentRecord {
    /// The text this record would write, when it carries one.
    pub fn text(&self) -> Option<&str> {
        match &self.action {
            AgentAction::New { text, .. } => Some(text),
            AgentAction::Reaffirm { text, .. } => text.as_deref(),
        }
    }
}

/// `memory.agreements.needs_human_threshold` and `memory.agreements.max_items`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentLimits {
    pub needs_human_threshold: u32,
    pub max_items: usize,
}

/// What applying a batch of agent records changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentApplied {
    pub added: Vec<String>,
    pub reaffirmed: Vec<String>,
    /// Ids promoted to `needs-human` by this batch.
    pub flagged: Vec<String>,
    pub evicted: Vec<String>,
    /// Records that changed nothing and why, for the receipt.
    pub notes: Vec<String>,
}

impl AgentApplied {
    pub fn changed(&self) -> bool {
        !self.added.is_empty() || !self.reaffirmed.is_empty() || !self.evicted.is_empty()
    }

    /// The commit body line counting this batch's agreement changes.
    pub fn summary(&self) -> String {
        format!(
            "Agreements: {} added, {} reaffirmed, {} flagged for the person.",
            self.added.len(),
            self.reaffirmed.len(),
            self.flagged.len()
        )
    }
}

impl Agreements {
    /// The index of the entry with `id`.
    pub fn position(&self, id: &str) -> Option<usize> {
        self.entries.iter().position(|entry| entry.id == id)
    }

    /// The data of the [`FLAGGED_ENTRY`] announcing entry `id`.
    pub fn flagged_data(&self, id: &str) -> Option<serde_json::Value> {
        let entry = &self.entries[self.position(id)?];
        Some(serde_json::json!({
            "id": entry.id,
            "text": entry.text,
            "n": entry.breaks,
            "by": entry.by,
        }))
    }

    fn position_of(&self, text: &str) -> Option<usize> {
        let id = derive_id(text);
        let normalized = normalize_text(text);
        self.position(&id).or_else(|| {
            self.entries
                .iter()
                .position(|entry| normalize_text(&entry.text) == normalized)
        })
    }

    fn record_break(
        &mut self,
        index: usize,
        record: &AgentRecord,
        text: Option<&str>,
        limits: AgentLimits,
        applied: &mut AgentApplied,
    ) {
        let entry = &mut self.entries[index];
        let key = event_key(&entry.id, &record.session_id, &record.message_id);
        if entry.history.contains(&HistoryLine::Event(key.clone())) {
            return;
        }
        entry.breaks = entry.breaks.saturating_add(1);
        entry.events += 1;
        entry.last.clone_from(&record.date);
        entry.history.push(HistoryLine::Event(key));
        if entry.by == "agent"
            && let Some(text) = text
        {
            text.clone_into(&mut entry.text);
        }
        applied.reaffirmed.push(entry.id.clone());
        if entry.breaks >= limits.needs_human_threshold && !entry.blocks_work() {
            "needs-human".clone_into(&mut entry.status);
            applied.flagged.push(entry.id.clone());
        }
    }

    /// Apply a facts batch's agreement records (`memory-surface.md` §8.1).
    pub fn apply_agent(&mut self, records: &[AgentRecord], limits: AgentLimits) -> AgentApplied {
        let committed: Vec<String> = self.entries.iter().map(|entry| entry.id.clone()).collect();
        let mut applied = AgentApplied::default();
        for record in records {
            match &record.action {
                AgentAction::Reaffirm { id, text } => match self.position(id) {
                    Some(index) => {
                        self.record_break(index, record, text.as_deref(), limits, &mut applied);
                    }
                    None => applied.notes.push(format!(
                        "agreement {id} was reaffirmed but no longer exists"
                    )),
                },
                AgentAction::New { applies, text } => {
                    if let Some(index) = self.position_of(text) {
                        self.record_break(index, record, None, limits, &mut applied);
                        continue;
                    }
                    if self.entries.len() >= limits.max_items {
                        let oldest = self
                            .entries
                            .iter()
                            .enumerate()
                            .filter(|(_, entry)| {
                                entry.by == "agent"
                                    && entry.status == "active"
                                    && entry.breaks <= 1
                                    && committed.contains(&entry.id)
                            })
                            .min_by(|(_, left), (_, right)| {
                                (&left.last, &left.since, &left.id).cmp(&(
                                    &right.last,
                                    &right.since,
                                    &right.id,
                                ))
                            })
                            .map(|(index, _)| index);
                        let Some(oldest) = oldest else {
                            applied.notes.push(format!(
                                "new agreement refused: all {} entries are in use and none can be evicted",
                                self.entries.len()
                            ));
                            continue;
                        };
                        applied.evicted.push(self.entries.remove(oldest).id);
                    }
                    let id = derive_id(text);
                    let key = event_key(&id, &record.session_id, &record.message_id);
                    let mut entry = Agreement {
                        scope: applies.clone(),
                        text: text.clone(),
                        id: id.clone(),
                        by: "agent".to_owned(),
                        breaks: 1,
                        since: record.date.clone(),
                        last: record.date.clone(),
                        status: "active".to_owned(),
                        events: 1,
                        history: vec![HistoryLine::Event(key)],
                    };
                    if entry.breaks >= limits.needs_human_threshold {
                        "needs-human".clone_into(&mut entry.status);
                        applied.flagged.push(id.clone());
                    }
                    self.entries.push(entry);
                    applied.added.push(id);
                }
            }
        }
        applied
    }

    /// `/agreements add`: a person-authored entry; a matching entry is re-attributed to the
    /// person with the new text and scope, keeping its counts. Returns the entry id.
    pub fn add_human(&mut self, text: &str, scope: &str, today: &str) -> String {
        if let Some(index) = self.position_of(text) {
            let entry = &mut self.entries[index];
            "human".clone_into(&mut entry.by);
            text.clone_into(&mut entry.text);
            scope.clone_into(&mut entry.scope);
            return entry.id.clone();
        }
        let id = derive_id(text);
        self.entries.push(Agreement {
            scope: scope.to_owned(),
            text: text.to_owned(),
            id: id.clone(),
            by: "human".to_owned(),
            breaks: 0,
            since: today.to_owned(),
            last: String::new(),
            status: "active".to_owned(),
            events: 0,
            history: Vec::new(),
        });
        id
    }

    /// `/agreements ack`: reset the count of each matching entry; returns (matched, unmatched).
    pub fn ack(&mut self, ids: &[String], today: &str) -> (Vec<String>, Vec<String>) {
        let mut matched = Vec::new();
        let mut unmatched = Vec::new();
        for id in ids {
            match self.position(id) {
                Some(index) => {
                    let entry = &mut self.entries[index];
                    entry.breaks = 0;
                    entry.events = 0;
                    "active".clone_into(&mut entry.status);
                    entry.history.push(HistoryLine::Ack(today.to_owned()));
                    matched.push(id.clone());
                }
                None => unmatched.push(id.clone()),
            }
        }
        (matched, unmatched)
    }

    /// `/agreements drop`: remove each matching entry with its history; returns (matched, unmatched).
    pub fn drop_ids(&mut self, ids: &[String]) -> (Vec<String>, Vec<String>) {
        let mut matched = Vec::new();
        let mut unmatched = Vec::new();
        for id in ids {
            match self.position(id) {
                Some(index) => {
                    self.entries.remove(index);
                    matched.push(id.clone());
                }
                None => unmatched.push(id.clone()),
            }
        }
        (matched, unmatched)
    }

    /// The `/agreements` listing: entries needing the person first, then the rest in file order.
    pub fn listing(&self) -> String {
        let mut ordered: Vec<&Agreement> = self.blocking().collect();
        ordered.extend(self.entries.iter().filter(|entry| !entry.blocks_work()));
        ordered
            .iter()
            .map(|entry| {
                let flag = if entry.blocks_work() {
                    " NEEDS-HUMAN"
                } else {
                    ""
                };
                let last = if entry.last.is_empty() {
                    "never"
                } else {
                    entry.last.as_str()
                };
                format!(
                    "{}  [{}] [{}] broken x{}{flag}\n{}\nsince {}, last {last}",
                    entry.id, entry.scope, entry.by, entry.breaks, entry.text, entry.since
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

fn split_frontmatter(source: &str) -> (Option<String>, &str) {
    let mut description = None;
    let rest = match source.strip_prefix("---\n") {
        Some(rest) => rest,
        None => return (None, source),
    };
    let Some((front, body)) = rest.split_once("\n---\n") else {
        return (None, source);
    };
    for line in front.lines() {
        if let Some(value) = line.strip_prefix("description:") {
            description = Some(value.trim().to_owned());
        }
    }
    (description, body)
}

fn agreement_comment<'a>(line: &'a str, label: &str) -> Option<&'a str> {
    let inner = line.trim().strip_prefix("<!--")?.strip_suffix("-->")?;
    let value = inner.trim().strip_prefix(label)?;
    Some(value.trim())
}

fn parse_entry(line: &str) -> Option<Agreement> {
    let rest = line.strip_prefix("- [")?;
    let (scope, rest) = rest.split_once("] ")?;
    let (text, meta) = match rest.split_once("<!--") {
        Some((text, meta)) => (text.trim_end(), meta),
        None => (rest.trim_end(), ""),
    };
    if text.is_empty() {
        return None;
    }
    let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
    let meta = meta.strip_suffix("-->").unwrap_or(meta);
    for part in meta.split(';') {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };
        fields.insert(key.trim(), value.trim());
    }
    Some(Agreement {
        scope: scope.to_owned(),
        text: text.to_owned(),
        id: fields.get("id").copied().unwrap_or_default().to_owned(),
        by: fields.get("by").copied().unwrap_or_default().to_owned(),
        breaks: fields
            .get("n")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        since: fields.get("since").copied().unwrap_or_default().to_owned(),
        last: fields.get("last").copied().unwrap_or_default().to_owned(),
        status: fields.get("status").copied().unwrap_or("active").to_owned(),
        events: 0,
        history: Vec::new(),
    })
}

/// One block considered for projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Path relative to the store root, with `/` separators.
    pub path: String,
    /// Block body with frontmatter stripped.
    pub body: String,
    /// `description:` frontmatter value.
    pub description: Option<String>,
    /// `expires:` frontmatter value, unparsed.
    pub expires: Option<String>,
    /// `read_only: "true"`.
    pub read_only: bool,
}

impl Block {
    /// Parse one block from its raw file contents.
    pub fn parse(path: impl Into<String>, source: &str) -> Self {
        let path = path.into();
        let mut description = None;
        let mut expires = None;
        let mut read_only = false;
        let mut body = source;
        if let Some(rest) = source.strip_prefix("---\n")
            && let Some((front, after)) = rest.split_once("\n---\n")
        {
            body = after;
            for line in front.lines() {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                let value = value.trim().trim_matches('"').to_owned();
                match key.trim() {
                    "description" => description = Some(value),
                    "expires" => expires = Some(value),
                    "read_only" => read_only = value.eq_ignore_ascii_case("true"),
                    _ => {}
                }
            }
        }
        Self {
            path,
            body: body.to_owned(),
            description,
            expires,
            read_only,
        }
    }

    /// Whether this block is a projected `system/` block rather than a name-only entry.
    pub fn is_system(&self) -> bool {
        self.path.starts_with("system/") && self.path.ends_with(".md")
    }

    /// Whether the block has expired against `now`.
    ///
    /// Both sides compare at date granularity: a block whose `expires` is `2026-11-10` still
    /// projects on that date and stops the day after, whether `expires` is a date or an instant.
    pub fn is_expired(&self, now: &str) -> bool {
        let Some(expires) = &self.expires else {
            return false;
        };
        expires.get(..10).unwrap_or(expires) < now.get(..10).unwrap_or(now)
    }

    /// The section name used for a `system/` block: the file stem.
    pub fn section(&self) -> &str {
        self.path
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".md"))
            .unwrap_or(&self.path)
    }
}

/// The result of projecting a store's blocks into a prompt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Projection {
    /// Slots keyed by section name, in `SLOT_BLOCKS` order first, then file order.
    pub slots: Vec<(String, String)>,
    /// Names of blocks that are listed but not injected.
    pub names: Vec<String>,
    /// Blocks dropped for being malformed or expired, with the reason.
    pub skipped: Vec<(String, String)>,
}

impl Projection {
    /// The rendered projection: named slots, then the name-only index.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (slot, body) in &self.slots {
            out.push_str(&format!("<{slot}>\n{}\n</{slot}>\n", body.trim_end()));
        }
        if !self.names.is_empty() {
            out.push_str("<external_projection>\n");
            for name in &self.names {
                out.push_str(name);
                out.push('\n');
            }
            out.push_str("</external_projection>\n");
        }
        out
    }
}

/// Project parsed blocks for a run starting at `now`.
///
/// Malformed blocks (no `description:` frontmatter) and expired blocks are reported in
/// [`Projection::skipped`] rather than silently dropped.
pub fn project(blocks: &[Block], now: &str) -> Result<Projection, ProjectionError> {
    let mut projection = Projection::default();
    for block in blocks {
        if block.description.is_none() {
            projection
                .skipped
                .push((block.path.clone(), "no description frontmatter".to_owned()));
            continue;
        }
        if block.is_expired(now) {
            projection
                .skipped
                .push((block.path.clone(), "expired".to_owned()));
            continue;
        }
        if !block.is_system() {
            projection.names.push(block.path.clone());
            continue;
        }
        let section = block.section().to_owned();
        projection.slots.push((section, block.body.clone()));
    }
    projection.slots.sort_by_key(|(slot, _)| {
        let index = SLOT_BLOCKS
            .iter()
            .position(|name| name.trim_end_matches(".md") == slot);
        (index.is_none(), index.unwrap_or(usize::MAX))
    });
    if let Some(slot) = projection
        .slots
        .iter()
        .find(|(slot, _)| slot == "agreements")
    {
        let agreements = Agreements::parse(&slot.1);
        if let Some(first) = agreements.blocking().next() {
            return Err(ProjectionError(format!(
                "agreement {} is needs-human ({} break(s)): {}",
                first.id, first.breaks, first.text
            )));
        }
    }
    Ok(projection)
}

/// Load `<root>/system/*.md` blocks as projection inputs.
///
/// A whole-store loader is deliberately out of scope here: the MIT store keeps structured
/// memories in SQLite and only the `system/` slot tree on disk, so callers pass the blocks they
/// already have. This helper exists for the disk half.
pub fn system_blocks(root: &Path) -> std::io::Result<Vec<Block>> {
    let dir = root.join("system");
    let mut blocks = Vec::new();
    if !dir.is_dir() {
        return Ok(blocks);
    }
    let mut paths: Vec<_> = std::fs::read_dir(&dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    paths.sort();
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let source = std::fs::read_to_string(&path)?;
        blocks.push(Block::parse(format!("system/{name}"), &source));
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGREE: &str = "---
description: Agreements - standing working agreements
---
- [global] Keep the build green. <!-- id: 9b79da6144; by: agent; n: 2; since: 2026-10-06; last: 2026-10-18; status: active -->
<!-- agreement-event: 37c5491d7b83c3caa1c1ef2961203409bed941505ceda11fc117a31effbd82b8 -->
<!-- agreement-event: 6bbd64aada62cd3983ff5aafd613731ece5ab1d8c745249241446bbdb03f2683 -->
- [project] No cloud deploy. <!-- id: 137f2b97ee; by: agent; n: 8; since: 2026-10-06; last: 2026-10-26; status: needs-human -->
";

    #[test]
    fn parses_every_field_of_an_agreement_entry() {
        let parsed = Agreements::parse(AGREE);
        assert_eq!(parsed.entries.len(), 2);
        let first = &parsed.entries[0];
        assert_eq!(first.scope, "global");
        assert_eq!(first.text, "Keep the build green.");
        assert_eq!(first.id, "9b79da6144");
        assert_eq!(first.by, "agent");
        assert_eq!(first.breaks, 2);
        assert_eq!(first.since, "2026-10-06");
        assert_eq!(first.last, "2026-10-18");
        assert_eq!(first.status, "active");
        assert_eq!(first.events, 2);
        assert!(first.history_mismatch().is_none());
    }

    #[test]
    fn a_needs_human_agreement_blocks_work() {
        let parsed = Agreements::parse(AGREE);
        let blocking: Vec<_> = parsed.blocking().map(|entry| entry.id.as_str()).collect();
        assert_eq!(blocking, ["137f2b97ee"]);
    }

    #[test]
    fn an_entry_without_events_reports_the_missing_history() {
        let source = "- [project] No cloud deploy. <!-- id: 137f2b97ee; by: agent; n: 8; since: 2026-10-06; last: 2026-10-26; status: needs-human -->\n";
        let parsed = Agreements::parse(source);
        let mismatch = parsed.entries[0].history_mismatch().expect("mismatch");
        assert!(mismatch.contains("records 8 break(s) but has 0 event line(s)"));
    }

    #[test]
    fn unknown_status_and_scope_values_survive_a_parse() {
        let source = "- [team] Something new. <!-- id: abc123def456; by: human; n: 1; since: 2026-01-01; last: 2026-01-02; status: deferred -->\n";
        let parsed = Agreements::parse(source);
        assert_eq!(parsed.entries[0].status, "deferred");
        assert_eq!(parsed.entries[0].scope, "team");
        assert_eq!(parsed.entries[0].by, "human");
        assert!(!parsed.entries[0].blocks_work());
    }

    #[test]
    fn frontmatter_and_entries_round_trip() {
        let parsed = Agreements::parse(AGREE);
        assert_eq!(
            parsed.description.as_deref(),
            Some("Agreements - standing working agreements")
        );
        let rendered = parsed.render();
        assert!(rendered.starts_with("---\ndescription: Agreements"));
        assert!(rendered.contains("- [global] Keep the build green. <!-- id: 9b79da6144; by: agent; n: 2; since: 2026-10-06; last: 2026-10-18; status: active -->"));
        assert_eq!(rendered.matches("<!-- agreement-event:").count(), 2);
    }

    #[test]
    fn projection_injects_system_blocks_and_only_names_the_rest() {
        let blocks = vec![
            Block::parse(
                "system/persona.md",
                "---\ndescription: Persona\n---\nYou are someone.\n",
            ),
            Block::parse(
                "notes/facts/2026-11.md",
                "---\ndescription: Facts\n---\nsecret body\n",
            ),
            Block::parse(
                "people/human/observations.md",
                "---\ndescription: Obs\n---\nbody\n",
            ),
        ];
        let projection = project(&blocks, "2026-11-10").expect("projection");
        assert_eq!(projection.slots.len(), 1);
        assert_eq!(projection.slots[0].0, "persona");
        assert_eq!(projection.slots[0].1, "You are someone.\n");
        assert_eq!(
            projection.names,
            ["notes/facts/2026-11.md", "people/human/observations.md"]
        );
        let rendered = projection.render();
        assert!(rendered.contains("<persona>\nYou are someone.\n</persona>"));
        assert!(!rendered.contains("secret body"));
        assert!(rendered.contains("<external_projection>\nnotes/facts/2026-11.md"));
    }

    #[test]
    fn a_block_without_a_description_is_reported_not_projected() {
        let blocks = vec![Block::parse("system/rules.md", "no frontmatter here\n")];
        let projection = project(&blocks, "2026-11-10").expect("projection");
        assert!(projection.slots.is_empty());
        assert_eq!(
            projection.skipped,
            [(
                "system/rules.md".to_owned(),
                "no description frontmatter".to_owned()
            )]
        );
    }

    #[test]
    fn an_expired_block_stops_projecting_without_being_rewritten() {
        let source = "---\ndescription: Temporary\nexpires: 2026-11-10\n---\nstale\n";
        let block = Block::parse("system/temp.md", source);
        assert!(block.is_expired("2026-11-11"));
        assert!(!block.is_expired("2026-11-10"));
        assert!(!block.is_expired("2026-11-09"));
        let projection = project(&[block], "2026-11-11").expect("projection");
        assert_eq!(
            projection.skipped,
            [("system/temp.md".to_owned(), "expired".to_owned())]
        );
    }

    #[test]
    fn slot_blocks_come_before_ordinary_system_notes() {
        let blocks = vec![
            Block::parse(
                "system/deploy-rule.md",
                "---\ndescription: Deploy\n---\nbody\n",
            ),
            Block::parse(
                "system/self-aware.md",
                "---\ndescription: Self\n---\nbody\n",
            ),
            Block::parse(
                "system/persona.md",
                "---\ndescription: Persona\n---\nbody\n",
            ),
        ];
        let projection = project(&blocks, "2026-11-10").expect("projection");
        let order: Vec<_> = projection
            .slots
            .iter()
            .map(|(slot, _)| slot.as_str())
            .collect();
        assert_eq!(order, ["persona", "self-aware", "deploy-rule"]);
    }

    #[test]
    fn a_needs_human_agreement_fails_the_projection() {
        let blocks = vec![Block::parse("system/agreements.md", AGREE)];
        let error = project(&blocks, "2026-11-10").expect_err("needs-human must fail");
        assert!(error.0.contains("137f2b97ee"));
        assert!(error.0.contains("No cloud deploy."));
    }

    const LIMITS: AgentLimits = AgentLimits {
        needs_human_threshold: 3,
        max_items: 64,
    };

    fn new_record(text: &str, message: &str) -> AgentRecord {
        AgentRecord {
            action: AgentAction::New {
                applies: "project".to_owned(),
                text: text.to_owned(),
            },
            date: "2026-12-10".to_owned(),
            session_id: "s1".to_owned(),
            message_id: message.to_owned(),
        }
    }

    fn reaffirm(id: &str, message: &str) -> AgentRecord {
        AgentRecord {
            action: AgentAction::Reaffirm {
                id: id.to_owned(),
                text: None,
            },
            date: "2026-12-11".to_owned(),
            session_id: "s1".to_owned(),
            message_id: message.to_owned(),
        }
    }

    #[test]
    fn a_new_agreement_is_added_once_and_a_replay_changes_nothing() {
        let mut agreements = Agreements::default();
        let applied = agreements.apply_agent(&[new_record("Never force push", "u1")], LIMITS);
        assert_eq!(applied.added.len(), 1);
        let entry = &agreements.entries[0];
        assert_eq!(
            (entry.by.as_str(), entry.breaks, entry.events),
            ("agent", 1, 1)
        );
        assert_eq!(entry.id, derive_id("never   FORCE push"));
        let rendered = agreements.render();
        let mut replayed = Agreements::parse(&rendered);
        let again = replayed.apply_agent(&[new_record("Never force push", "u1")], LIMITS);
        assert!(!again.changed(), "{again:?}");
        assert_eq!(replayed.render(), rendered);
    }

    #[test]
    fn three_breaks_from_three_messages_flag_the_agreement_once() {
        let mut agreements = Agreements::default();
        agreements.apply_agent(&[new_record("Never force push", "u1")], LIMITS);
        let id = agreements.entries[0].id.clone();
        let applied = agreements.apply_agent(&[reaffirm(&id, "u2"), reaffirm(&id, "u3")], LIMITS);
        assert_eq!(applied.flagged, vec![id.clone()]);
        assert_eq!(agreements.entries[0].status, "needs-human");
        assert_eq!(agreements.entries[0].last, "2026-12-11");
        let later = agreements.apply_agent(&[reaffirm(&id, "u4")], LIMITS);
        assert!(later.flagged.is_empty());
        assert_eq!(agreements.entries[0].breaks, 4);
    }

    #[test]
    fn a_reaffirm_of_a_vanished_id_is_noted_and_changes_nothing() {
        let mut agreements = Agreements::default();
        let applied = agreements.apply_agent(&[reaffirm("000000000000", "u1")], LIMITS);
        assert!(!applied.changed());
        assert_eq!(applied.notes.len(), 1);
    }

    #[test]
    fn a_full_store_evicts_the_oldest_single_break_agent_entry_or_refuses() {
        let limits = AgentLimits {
            needs_human_threshold: 9,
            max_items: 8,
        };
        let mut agreements = Agreements::default();
        for index in 0..8 {
            let mut record = new_record(&format!("rule number {index}"), &format!("u{index}"));
            record.date = format!("2026-12-0{}", index + 1);
            agreements.apply_agent(&[record], limits);
        }
        let oldest = agreements.entries[0].id.clone();
        let mut stored = Agreements::parse(&agreements.render());
        let applied = stored.apply_agent(&[new_record("a ninth rule", "u9")], limits);
        assert_eq!(applied.evicted, vec![oldest]);
        assert_eq!(stored.entries.len(), 8);

        let mut busy = Agreements::parse(&agreements.render());
        for entry in &mut busy.entries {
            entry.breaks = 2;
        }
        let refused = busy.apply_agent(&[new_record("a ninth rule", "u9")], limits);
        assert!(refused.added.is_empty());
        assert_eq!(refused.notes.len(), 1);
        assert_eq!(busy.entries.len(), 8);
    }

    #[test]
    fn an_ack_resets_the_count_and_keeps_the_history_consistent() {
        let mut agreements = Agreements::parse(AGREE);
        let (matched, unmatched) = agreements.ack(&["137f2b97ee".to_owned()], "2026-12-10");
        assert_eq!((matched.len(), unmatched.len()), (1, 0));
        let reparsed = Agreements::parse(&agreements.render());
        let entry = &reparsed.entries[1];
        assert_eq!((entry.breaks, entry.status.as_str()), (0, "active"));
        assert!(
            entry
                .history
                .contains(&HistoryLine::Ack("2026-12-10".to_owned()))
        );
        assert!(
            reparsed.mismatches().is_empty(),
            "{:?}",
            reparsed.mismatches()
        );
    }

    #[test]
    fn drop_removes_matches_and_reports_the_rest() {
        let mut agreements = Agreements::parse(AGREE);
        let (matched, unmatched) =
            agreements.drop_ids(&["9b79da6144".to_owned(), "nope".to_owned()]);
        assert_eq!(matched, ["9b79da6144"]);
        assert_eq!(unmatched, ["nope"]);
        assert!(!agreements.render().contains("Keep the build green"));
        assert!(!agreements.render().contains("37c5491d"));
    }

    #[test]
    fn a_person_added_agreement_starts_at_zero_and_matching_text_is_reattributed() {
        let mut agreements = Agreements::parse(AGREE);
        let reattributed = agreements.add_human("Keep the build green.", "project", "2026-12-10");
        assert_eq!(reattributed, "9b79da6144");
        let entry = &agreements.entries[0];
        assert_eq!(
            (entry.by.as_str(), entry.breaks, entry.scope.as_str()),
            ("human", 2, "project")
        );
        let fresh = agreements.add_human("Ship on Fridays", "global", "2026-12-10");
        let entry = &agreements.entries[agreements.position(&fresh).expect("added")];
        assert_eq!((entry.breaks, entry.last.as_str()), (0, ""));
        assert!(agreements.listing().contains("last never"));
        assert!(
            agreements
                .listing()
                .starts_with("137f2b97ee  [project] [agent] broken x8 NEEDS-HUMAN")
        );
    }

    #[test]
    fn a_person_added_agreement_carries_no_last_field_and_round_trips() {
        let mut agreements = Agreements::default();
        let id = agreements.add_human("Ship on Fridays", "global", "2026-12-10");
        let rendered = agreements.render();
        assert!(
            rendered.contains("since: 2026-12-10; status: active -->"),
            "{rendered}"
        );
        assert!(!rendered.contains("last:"), "{rendered}");
        let reparsed = Agreements::parse(&rendered);
        assert_eq!(reparsed.render(), rendered);
        let entry = &reparsed.entries[reparsed.position(&id).expect("entry")];
        assert_eq!(entry.last, "");
    }

    #[test]
    fn a_flagged_entry_announces_its_id_text_count_and_author() {
        let agreements = Agreements::parse(AGREE);
        let data = agreements.flagged_data("137f2b97ee").expect("entry");
        assert_eq!(data["id"], "137f2b97ee");
        assert_eq!(data["text"], "No cloud deploy.");
        assert_eq!(data["n"], 8);
        assert_eq!(data["by"], "agent");
        assert!(agreements.flagged_data("missing").is_none());
    }

    #[test]
    fn agreement_text_is_one_short_line_without_comment_markers() {
        assert!(validate_text("a <!-- b").is_err());
        assert!(validate_text("a --> b").is_err());
        assert!(validate_text("two\nlines").is_err());
        assert!(validate_text(&"x".repeat(MAX_TEXT_CHARS + 1)).is_err());
        assert_eq!(validate_text("  fine  ").as_deref(), Ok("fine"));
    }

    #[test]
    fn read_only_blocks_project_but_record_the_flag() {
        let block = Block::parse(
            "system/boundaries.md",
            "---\ndescription: Boundaries\nread_only: \"true\"\n---\nbody\n",
        );
        assert!(block.read_only);
        assert_eq!(block.body, "body\n");
    }
}
