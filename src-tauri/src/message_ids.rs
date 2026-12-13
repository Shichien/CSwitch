//! Portable message IDs for provider switches. Tool call_id and sealed items
//! belong to different namespaces and must not be rewritten as message IDs.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

pub(crate) fn valid(id: &str) -> bool {
    id.starts_with("msg")
        && id.len() <= 64
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn portable(id: &str) -> String {
    // A stable digest preserves identity across replay without truncating IDs
    // that share a long prefix (Magpie #4525). This is ID generation, not a
    // file checksum or an integrity check.
    let digest = Sha256::digest(id.as_bytes());
    // Keep the established mapping where it fits. Base64url packs the same
    // 128 bits into 22 characters for shorter IDs, including retained copies.
    if id.len() < 36 {
        return format!("msg_{}", URL_SAFE_NO_PAD.encode(&digest[..16]));
    }
    let digest = format!("{digest:x}");
    format!("msg_{}", &digest[..32])
}

/// Magpie's fitLine keeps Codex pagination and fork byte offsets stable.
pub(crate) fn fit_line(original: &str, updated: &str) -> Result<String, Box<dyn Error>> {
    let body = original.trim_end_matches(['\r', '\n']);
    let separator = &original[body.len()..];
    let updated = updated.trim_end_matches(['\r', '\n', ' ']);
    if updated.len() > body.len() {
        return Err("修复会增长历史记录并破坏 Codex 字节位置，已停止切换并保留原文件".into());
    }
    Ok(format!(
        "{updated}{}{separator}",
        " ".repeat(body.len() - updated.len())
    ))
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LineChange {
    line: usize,
    original: String,
    updated: String,
}

impl LineChange {
    pub(crate) fn backup_bytes(&self) -> u64 {
        (self.original.len() + self.updated.len()) as u64
    }
}

fn repair_item(item: &mut Value, metadata: Option<&mut Value>) -> bool {
    if item["type"] != "message" {
        return false;
    }
    let Some(id) = item.get("id").and_then(Value::as_str) else {
        return false;
    };
    if valid(id) {
        return false;
    }
    let old = id.to_owned();
    let new = portable(&old);
    item["id"] = Value::String(new.clone());
    if let Some(source) = metadata.and_then(|v| v.pointer_mut("/retained_source/id/message_id"))
        && source.as_str() == Some(&old)
    {
        *source = Value::String(new);
    }
    true
}

fn repair_record(record: &mut Value) -> bool {
    match record["type"].as_str() {
        Some("response_item") => {
            let object = record.as_object_mut().expect("record object");
            let mut metadata = object.remove("metadata");
            let changed = object
                .get_mut("payload")
                .is_some_and(|item| repair_item(item, metadata.as_mut()));
            if let Some(metadata) = metadata {
                object.insert("metadata".into(), metadata);
            }
            changed
        }
        Some("compacted") => {
            let Some(payload) = record["payload"].as_object_mut() else {
                return false;
            };
            let mut metadata = payload.remove("replacement_history_metadata");
            let mut changed = false;
            if let Some(items) = payload
                .get_mut("replacement_history")
                .and_then(Value::as_array_mut)
            {
                for (index, item) in items.iter_mut().enumerate() {
                    changed |= repair_item(item, metadata.as_mut().and_then(|v| v.get_mut(index)));
                }
            }
            if let Some(metadata) = metadata {
                payload.insert("replacement_history_metadata".into(), metadata);
            }
            changed
        }
        _ => false,
    }
}

/// Stage exact changed lines in the existing switch journal. Content, ordinal,
/// history_sequence, turn IDs, line count and all untouched bytes are retained.
pub(crate) fn collect(path: &Path) -> Result<Vec<LineChange>, Box<dyn Error>> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut changes = Vec::new();
    let mut original = String::new();
    let mut line = 0;
    while reader.read_line(&mut original)? != 0 {
        if line != 0 && original.contains("\"id\"") && original.contains("\"message\"") {
            let mut record: Value = serde_json::from_str(&original)
                .map_err(|e| format!("会话第 {} 行 JSON 无效 {}：{e}", line + 1, path.display()))?;
            if repair_record(&mut record) {
                let updated = fit_line(&original, &serde_json::to_string(&record)?)
                    .map_err(|e| format!("{} 第 {} 行：{e}", path.display(), line + 1))?;
                changes.push(LineChange {
                    line,
                    original: original.clone(),
                    updated,
                });
            }
        }
        original.clear();
        line += 1;
    }
    Ok(changes)
}

/// The reader is positioned after session_meta. Forward and rollback writes
/// validate every affected line before the caller atomically publishes it.
pub(crate) fn copy_body(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    changes: &[LineChange],
    restore: bool,
) -> Result<(), Box<dyn Error>> {
    if changes.is_empty() {
        std::io::copy(reader, writer)?;
        return Ok(());
    }
    let mut pending = changes.iter().peekable();
    let mut text = String::new();
    let mut line = 1;
    while reader.read_line(&mut text)? != 0 {
        if let Some(change) = pending.peek()
            && change.line == line
        {
            let expected = if restore {
                &change.updated
            } else {
                &change.original
            };
            if &text != expected && !(restore && text == change.original) {
                return Err(format!("会话第 {} 行在同步期间发生变化", line + 1).into());
            }
            writer.write_all(if restore {
                change.original.as_bytes()
            } else {
                change.updated.as_bytes()
            })?;
            pending.next();
        } else {
            writer.write_all(text.as_bytes())?;
        }
        text.clear();
        line += 1;
    }
    if pending.next().is_some() {
        return Err("会话在同步期间被截断".into());
    }
    Ok(())
}

pub(crate) fn verify(path: &Path, changes: &[LineChange]) -> Result<(), Box<dyn Error>> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut text = String::new();
    let mut pending = changes.iter().peekable();
    let mut line = 0;
    while reader.read_line(&mut text)? != 0 {
        if let Some(change) = pending.peek()
            && change.line == line
        {
            if text != change.updated {
                return Err("会话消息编号修复验证失败".into());
            }
            pending.next();
        }
        text.clear();
        line += 1;
        if pending.peek().is_none() {
            return Ok(());
        }
    }
    Err("会话消息编号修复验证时文件被截断".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repairs_retained_messages_without_touching_text_tools_or_seals() {
        let mut row = json!({"type":"response_item","payload":{"type":"message","id":"call_old","role":"assistant","content":[{"type":"output_text","text":"call_old"}]},"metadata":{"history_sequence":187,"retained_source":{"id":{"message_id":"call_old","turn_id":"unchanged"}}}});
        assert!(repair_record(&mut row));
        let id = row["payload"]["id"].as_str().unwrap();
        assert!(valid(id));
        assert_eq!(row["metadata"]["retained_source"]["id"]["message_id"], id);
        assert_eq!(row["payload"]["content"][0]["text"], "call_old");
        assert_eq!(row["metadata"]["history_sequence"], 187);
        assert!(!repair_record(&mut row));
        for kind in [
            "function_call",
            "function_call_output",
            "reasoning",
            "compaction",
        ] {
            let mut row = json!({"type":"response_item","payload":{"type":kind,"id":"call_old","call_id":"call_pair","encrypted_content":"sealed"}});
            let original = row.clone();
            assert!(!repair_record(&mut row));
            assert_eq!(row, original);
        }
    }

    #[test]
    fn bounds_ids_and_repairs_compacted_history_with_matching_metadata() {
        let old = format!("msg_{}", "a".repeat(420));
        let mut row = json!({"type":"compacted","payload":{"replacement_history":[{"type":"message","id":old,"role":"assistant","content":[]}],"replacement_history_metadata":[{"retained_source":{"id":{"message_id":old}}}]}});
        assert!(repair_record(&mut row));
        let id = row["payload"]["replacement_history"][0]["id"]
            .as_str()
            .unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(
            row["payload"]["replacement_history_metadata"][0]["retained_source"]["id"]["message_id"],
            id
        );
        assert_eq!(id, portable(&old));
        assert_ne!(id, portable(&(old + "b")));
    }

    #[test]
    fn short_ids_fit_dense_lines_and_match_compacted_references() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-test.jsonl");
        for len in 26..=37 {
            let old = format!("item_{}", "a".repeat(len - 5));
            let item = json!({"type":"message","id":old,"content":[]});
            let meta = json!({"retained_source":{"id":{"message_id":old}}});
            let row = json!({"type":"response_item","payload":item});
            let compact = json!({"type":"compacted","payload":{"replacement_history":[item],"replacement_history_metadata":[meta]}});
            std::fs::write(&path, format!("{{}}\n{row}\r\n{compact}")).unwrap();
            let changes = collect(&path).unwrap();
            assert_eq!(changes.len(), 2);
            let id = portable(&old);
            assert!(valid(&id));
            assert_eq!(id.len(), if len < 36 { 26 } else { 36 });
            for change in &changes {
                assert_eq!(change.original.len(), change.updated.len());
                assert_eq!(
                    change.original.replace(&old, &id).trim_end(),
                    change.updated.trim_end()
                );
            }
        }
    }

    #[test]
    fn changed_lines_round_trip_exactly_and_detect_concurrent_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-test.jsonl");
        let original = "{\"type\":\"session_meta\"}\r\n{ \"type\": \"response_item\", \"payload\": {\"type\":\"message\",\"id\":\"call_0123456789abcdef0123456789abcdef\",\"content\":[]} }\r\n{\"type\":\"event_msg\",\"payload\":{\"text\":\"unchanged\"}}";
        std::fs::write(&path, original).unwrap();
        let changes = collect(&path).unwrap();
        assert_eq!(changes.len(), 1);
        let body = original.split_once('\n').unwrap().1;
        let mut updated = Vec::new();
        copy_body(&mut body.as_bytes(), &mut updated, &changes, false).unwrap();
        assert_eq!(updated.len(), body.len());
        let mut restored = Vec::new();
        copy_body(&mut updated.as_slice(), &mut restored, &changes, true).unwrap();
        assert_eq!(restored, body.as_bytes());
        assert!(
            copy_body(
                &mut body
                    .replace("call_0123456789abcdef0123456789abcdef", "call_edit")
                    .as_bytes(),
                &mut Vec::new(),
                &changes,
                false
            )
            .is_err()
        );
        assert!(copy_body(&mut "".as_bytes(), &mut Vec::new(), &changes, true).is_err());
    }

    #[test]
    fn preserves_byte_offsets_and_rejects_growth() {
        let original = "{\"id\":\"call_abc\"}\r\n";
        let fitted = fit_line(original, "{\"id\":\"msg_abc\"}").unwrap();
        assert_eq!(fitted.len(), original.len());
        assert!(fitted.ends_with(" \r\n"));
        assert!(fit_line("{}\n", "{\"more\":1}").is_err());
    }
}
