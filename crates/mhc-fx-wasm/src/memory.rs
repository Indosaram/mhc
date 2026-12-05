//! Receipt-backed owner memory ledger for `mhc-fx-wasm` (`memory_receipts`, `memory_forget`, `memory_correct`).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryReceipt {
    pub receipt_id: String,
    pub session_id: String,
    pub content: String,
    pub status: ReceiptStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Active,
    Forgotten,
    Superseded,
}

#[derive(Default)]
pub struct OwnerMemoryLedger {
    receipts: Mutex<BTreeMap<String, MemoryReceipt>>,
}

impl OwnerMemoryLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_ingest(&self, durable_session_id: &str, text: &str) -> MemoryReceipt {
        let mut guard = self.receipts.lock().unwrap_or_else(PoisonError::into_inner);
        let ordinal = guard.len() + 1;
        let mut hasher = Sha256::new();
        hasher.update(durable_session_id.as_bytes());
        hasher.update(b":");
        hasher.update(ordinal.to_string().as_bytes());
        hasher.update(b":");
        hasher.update(text.as_bytes());
        let digest = hex::encode(hasher.finalize());
        let receipt_id = format!("rcpt-{}", &digest[..16]);
        let receipt = MemoryReceipt {
            receipt_id: receipt_id.clone(),
            session_id: durable_session_id.to_owned(),
            content: text.to_owned(),
            status: ReceiptStatus::Active,
            superseded_by: None,
        };
        guard.insert(receipt_id, receipt.clone());
        receipt
    }

    pub fn handle_request(&self, name: &str, data: &Value) -> Result<Value, (String, String)> {
        match name {
            "memory_receipts" => {
                let guard = self.receipts.lock().unwrap_or_else(PoisonError::into_inner);
                let items: Vec<&MemoryReceipt> = guard
                    .values()
                    .filter(|r| r.status == ReceiptStatus::Active)
                    .collect();
                Ok(json!({ "receipts": items }))
            }
            "memory_forget" => {
                let receipt_id = data
                    .get("receiptId")
                    .or_else(|| data.get("receipt_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        (
                            "invalid_memory_request".to_owned(),
                            "memory_forget requires non-empty receiptId".to_owned(),
                        )
                    })?;
                let mut guard = self.receipts.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(entry) = guard.get_mut(receipt_id) else {
                    return Err((
                        "receipt_not_found".to_owned(),
                        format!("memory receipt '{receipt_id}' was not found"),
                    ));
                };
                entry.status = ReceiptStatus::Forgotten;
                Ok(json!({
                    "receiptId": receipt_id,
                    "status": "forgotten",
                }))
            }
            "memory_correct" => {
                let receipt_id = data
                    .get("receiptId")
                    .or_else(|| data.get("receipt_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        (
                            "invalid_memory_request".to_owned(),
                            "memory_correct requires non-empty receiptId".to_owned(),
                        )
                    })?;
                let replacement = data
                    .get("replacement")
                    .or_else(|| data.get("content"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        (
                            "invalid_memory_request".to_owned(),
                            "memory_correct requires non-empty replacement".to_owned(),
                        )
                    })?;
                let session_id = {
                    let guard = self.receipts.lock().unwrap_or_else(PoisonError::into_inner);
                    let Some(existing) = guard.get(receipt_id) else {
                        return Err((
                            "receipt_not_found".to_owned(),
                            format!("memory receipt '{receipt_id}' was not found"),
                        ));
                    };
                    existing.session_id.clone()
                };
                let created = self.record_ingest(&session_id, replacement);
                let mut guard = self.receipts.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(existing) = guard.get_mut(receipt_id) {
                    existing.status = ReceiptStatus::Superseded;
                    existing.superseded_by = Some(created.receipt_id.clone());
                }
                Ok(json!({
                    "supersededReceiptId": receipt_id,
                    "receipt": created,
                }))
            }
            other => Err((
                "unsupported_extension_request".to_owned(),
                format!("unknown owner memory request '{other}'"),
            )),
        }
    }
}
