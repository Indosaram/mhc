//! Port of senpi `packages/coding-agent/src/core/compaction-reply-language.ts`.
//!
//! The reply language a compaction entry records (omo#11527, omo#12625). It is read from the whole
//! context the compaction replaces, previous summary included, before the resident mirror is trimmed
//! to the new window (senpi#3519): after that trim the turns that set the language are gone, so a
//! chained compaction (every deterministic checkpoint of one long tool-heavy turn) could not read it.

use serde_json::{Map, Value};

use crate::session_resident_store::ResidentStringStore;
use crate::user_language::{
    ReplyLanguage, recorded_reply_language, reply_language_of, reply_language_of_resident,
};

/// senpi `CompactionReplyLanguageFields`: the `userLanguage` / `userLanguageRequested` pair of a
/// compaction entry, both absent when the replaced context established no reply language.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionReplyLanguageFields {
    pub user_language: Option<String>,
    pub user_language_requested: Option<bool>,
}

impl CompactionReplyLanguageFields {
    pub(crate) fn insert_into(self, entry: &mut Map<String, Value>) {
        if let Some(language) = self.user_language {
            entry.insert("userLanguage".to_owned(), Value::from(language));
        }
        if let Some(requested) = self.user_language_requested {
            entry.insert("userLanguageRequested".to_owned(), Value::from(requested));
        }
    }
}

pub fn compaction_reply_language_fields(context: &[Value]) -> CompactionReplyLanguageFields {
    match reply_language_of(context) {
        None => CompactionReplyLanguageFields::default(),
        Some(ReplyLanguage {
            language,
            requested,
        }) => CompactionReplyLanguageFields {
            user_language: Some(language.to_owned()),
            user_language_requested: Some(requested),
        },
    }
}

pub(crate) fn compaction_reply_language_fields_resident(
    context: &[Value],
    store: &ResidentStringStore,
) -> CompactionReplyLanguageFields {
    match reply_language_of_resident(context, store) {
        None => CompactionReplyLanguageFields::default(),
        Some(ReplyLanguage {
            language,
            requested,
        }) => CompactionReplyLanguageFields {
            user_language: Some(language.to_owned()),
            user_language_requested: Some(requested),
        },
    }
}

/// Legacy forward-scan oracle matching `main` (`26a63f665`) for differential tests.
#[cfg(test)]
pub(crate) fn compaction_reply_language_fields_base(
    context: &[Value],
) -> CompactionReplyLanguageFields {
    match crate::user_language::reply_language_of_forward(context) {
        None => CompactionReplyLanguageFields::default(),
        Some(ReplyLanguage {
            language,
            requested,
        }) => CompactionReplyLanguageFields {
            user_language: Some(language.to_owned()),
            user_language_requested: Some(requested),
        },
    }
}

/// The summary replaces the user's own turns, so it carries the reply language they established: the
/// one the entry recorded, else (an entry written before the record existed) the one the user
/// messages still on the path establish.
pub fn annotate_compaction_user_language(head: &Value, messages: &mut [Value], path: &[&Value]) {
    if head.get("type").and_then(Value::as_str) != Some("compaction") {
        return;
    }
    let Some(reply_language) = compaction_reply_language(head, path) else {
        return;
    };
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("compactionSummary") {
            continue;
        }
        message["userLanguage"] = Value::from(reply_language.language);
        message["userLanguageRequested"] = Value::from(reply_language.requested);
    }
}

fn compaction_reply_language(entry: &Value, path: &[&Value]) -> Option<ReplyLanguage> {
    if entry.get("userLanguage").is_some() {
        return recorded_reply_language(
            entry.get("userLanguage"),
            entry.get("userLanguageRequested"),
        );
    }
    let end = path
        .iter()
        .position(|candidate| {
            std::ptr::eq(*candidate, entry) || candidate.get("id") == entry.get("id")
        })
        .unwrap_or(0);
    // The path is walked as the resident mirror holds it: a user message long enough to be held as a
    // resident token reads as no language here. Only entries written before the record existed take
    // this path, and the turns they still carry are short user prompts.
    reply_language_of(path[..end].iter().filter_map(|path_entry| {
        let message = path_entry.get("message")?;
        (path_entry.get("type").and_then(Value::as_str) == Some("message")
            && message.get("role").and_then(Value::as_str) == Some("user"))
        .then_some(message)
    }))
}
