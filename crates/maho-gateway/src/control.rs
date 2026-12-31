//! Control records (`docs/cleanroom/specs/tool-integrations.md` §9.2): requests one session leaves
//! for another (interrupt, close, model and reasoning changes, rename), applied by the target's
//! inbox poller, oldest first, and answered with a reply file the caller waits for.

use crate::store::{Store, json_files, now, valid_id, write_atomic};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

/// How long a reasoning change lasts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningScope {
    #[default]
    Session,
    /// The next turn only.
    Turn,
}

/// What the target is asked to do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlAction {
    Interrupt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    Close {
        graceful: bool,
    },
    SetModel {
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    SetReasoning {
        level: String,
        scope: ReasoningScope,
    },
    Rename {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
    },
}

/// One queued control request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRecord {
    pub version: u32,
    pub id: String,
    /// Session id of the caller.
    pub from: String,
    pub created_at: String,
    pub action: ControlAction,
}

/// The target's answer to a control record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControlReply {
    pub id: String,
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub data: Value,
}

impl ControlRecord {
    /// A record with a fresh id that sorts after every earlier one.
    pub fn new(from: &str, action: ControlAction) -> Self {
        let millis = jiff::Timestamp::now().as_millisecond();
        Self {
            version: crate::store::VERSION,
            id: format!("{millis:015}-{}", uuid::Uuid::new_v4().simple()),
            from: from.to_owned(),
            created_at: now(),
            action,
        }
    }
}

impl Store {
    fn control_dir(&self, session_id: &str) -> PathBuf {
        self.root().join("control").join(session_id)
    }

    fn reply_path(&self, id: &str) -> PathBuf {
        self.root().join("replies").join(format!("{id}.json"))
    }

    /// Queues `record` for `session_id`.
    ///
    /// # Errors
    /// Invalid ids or a filesystem error.
    pub fn send_control(&self, session_id: &str, record: &ControlRecord) -> std::io::Result<()> {
        if !valid_id(session_id) || !valid_id(&record.id) {
            return Err(std::io::Error::other("invalid session or control id"));
        }
        let bytes = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
        write_atomic(
            &self
                .control_dir(session_id)
                .join(format!("{}.json", record.id)),
            &bytes,
        )
    }

    /// Queued records of `session_id`, oldest first, with their files.
    pub fn pending_controls(&self, session_id: &str) -> Vec<(PathBuf, ControlRecord)> {
        if !valid_id(session_id) {
            return Vec::new();
        }
        json_files(&self.control_dir(session_id))
            .into_iter()
            .filter_map(|path| {
                let record = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
                Some((path, record))
            })
            .collect()
    }

    /// Writes the reply to control record `reply.id`.
    ///
    /// # Errors
    /// Invalid id or a filesystem error.
    pub fn write_reply(&self, reply: &ControlReply) -> std::io::Result<()> {
        if !valid_id(&reply.id) {
            return Err(std::io::Error::other("invalid control id"));
        }
        let bytes = serde_json::to_vec_pretty(reply).map_err(std::io::Error::other)?;
        write_atomic(&self.reply_path(&reply.id), &bytes)
    }

    /// Takes (reads and removes) the reply to control record `id`, if it arrived.
    pub fn take_reply(&self, id: &str) -> Option<ControlReply> {
        if !valid_id(id) {
            return None;
        }
        let path = self.reply_path(id);
        let reply = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
        let _ = fs::remove_file(&path);
        Some(reply)
    }
}

/// The receiving session, as the control applier sees it.
pub trait ControlHost {
    /// No turn is running.
    fn is_idle(&self) -> bool;
    /// The id of the running turn, if one runs.
    fn running_turn(&self) -> Option<String>;
    /// Aborts the running turn.
    ///
    /// # Errors
    /// The host refused.
    fn interrupt(&self) -> Result<(), String>;
    /// Stops the background jobs the running turn started; returns the stopped ones.
    fn stop_turn_jobs(&self) -> Vec<maho_ext_api::BackgroundJob>;
    /// Ends the session process cleanly.
    ///
    /// # Errors
    /// The host refused.
    fn close(&self) -> Result<(), String>;
    /// Switches to `model` (optionally of `provider`) through the normal model lookup; returns
    /// the applied `provider/id`.
    ///
    /// # Errors
    /// Unknown model, or the host refused.
    fn set_model(&self, model: &str, provider: Option<&str>) -> Result<String, String>;
    /// Sets the thinking level.
    ///
    /// # Errors
    /// Unknown level, or the host refused.
    fn set_reasoning(&self, level: &str, scope: ReasoningScope) -> Result<(), String>;
    /// Renames the session (its session name entry).
    ///
    /// # Errors
    /// The host refused.
    fn rename(&self, name: &str) -> Result<(), String>;
}

fn reply(id: &str, result: Result<Value, String>) -> ControlReply {
    match result {
        Ok(data) => ControlReply {
            id: id.to_owned(),
            applied: true,
            error: None,
            data,
        },
        Err(error) => ControlReply {
            id: id.to_owned(),
            applied: false,
            error: Some(error),
            data: Value::Null,
        },
    }
}

/// Applies the queued control records of `session_id`, oldest first. Model changes and graceful
/// closes wait for an idle point (they stay queued while a turn runs). Returns how many records
/// were applied.
pub fn apply_controls(store: &Store, session_id: &str, host: &dyn ControlHost) -> usize {
    let mut applied = 0;
    for (path, record) in store.pending_controls(session_id) {
        let idle = host.is_idle();
        let outcome = match &record.action {
            ControlAction::SetModel { .. } | ControlAction::Close { graceful: true } if !idle => {
                continue;
            }
            ControlAction::Interrupt { turn_id } => {
                let running = host.running_turn();
                match (running, turn_id) {
                    (None, _) => Ok(serde_json::json!({"interrupted": false, "background": []})),
                    (Some(running), Some(wanted)) if running != *wanted => {
                        Err(format!("turn {wanted} is not the running turn ({running})"))
                    }
                    (Some(_), _) => host.interrupt().map(|()| {
                        let background: Vec<Value> = host
                            .stop_turn_jobs()
                            .into_iter()
                            .map(|job| {
                                serde_json::json!({"id": job.id, "description": job.description})
                            })
                            .collect();
                        serde_json::json!({"interrupted": true, "background": background})
                    }),
                }
            }
            ControlAction::Close { .. } => {
                let _ = fs::remove_file(&path);
                store.forget(session_id);
                let _ =
                    store.write_reply(&reply(&record.id, Ok(serde_json::json!({"closed": true}))));
                if let Err(error) = host.close() {
                    maho_ext_api::diagnostic(&format!("gateway: close failed: {error}"));
                }
                applied += 1;
                continue;
            }
            ControlAction::SetModel { model, provider } => host
                .set_model(model, provider.as_deref())
                .and_then(|applied_model| {
                    store
                        .update_endpoint(session_id, |endpoint| {
                            endpoint.model = Some(applied_model.clone());
                        })
                        .map_err(|error| error.to_string())?;
                    Ok(serde_json::json!({"model": applied_model}))
                }),
            ControlAction::SetReasoning { level, scope } => {
                host.set_reasoning(level, *scope).and_then(|()| {
                    if *scope == ReasoningScope::Session {
                        store
                            .update_endpoint(session_id, |endpoint| {
                                endpoint.reasoning = Some(level.clone());
                            })
                            .map_err(|error| error.to_string())?;
                    }
                    Ok(serde_json::json!({"level": level}))
                })
            }
            ControlAction::Rename { name, alias } => name
                .as_deref()
                .map_or(Ok(()), |name| host.rename(name))
                .and_then(|()| {
                    let endpoint = store
                        .update_endpoint(session_id, |endpoint| {
                            if let Some(name) = name {
                                endpoint.name = Some(name.clone());
                            }
                            if let Some(alias) = alias {
                                endpoint.alias = Some(alias.clone());
                            }
                        })
                        .map_err(|error| error.to_string())?;
                    Ok(serde_json::json!({"name": endpoint.name, "alias": endpoint.alias}))
                }),
        };
        let _ = fs::remove_file(&path);
        if let Err(error) = store.write_reply(&reply(&record.id, outcome)) {
            maho_ext_api::diagnostic(&format!("gateway: cannot write a control reply: {error}"));
        }
        applied += 1;
    }
    applied
}
