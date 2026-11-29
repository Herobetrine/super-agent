//! Context compaction for prompts over the 6 MiB budget (E:352-360).
//!
//! Port of `native/src/context.rs::compact`. The native helper parsed the
//! packet into a key-sorted map and returned key-sorted JSON to Node, so the
//! compacted packet is emitted with recursively sorted keys to keep the
//! journaled `input` byte-identical in shape.

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::Path};
use tempfile::NamedTempFile;

#[path = "context_delivery.rs"]
pub mod delivery;

pub const MAX_PROMPT_BYTES: usize = 6 * 1024 * 1024;
const RESOLUTIONS_FIELD: &str = "resolved_questions";
const RESOLUTIONS_OVERHEAD: usize = RESOLUTIONS_FIELD.len() + 4; // Quotes, colon and comma.

/// Bytes available to an entire resolution array in the final wire view.
pub(crate) fn resolution_room(packet: &Map<String, Value>, prompt_bytes: usize) -> usize {
    let removed = packet
        .get("context_delivery")
        .and_then(|delivery| delivery["removed_fields"].as_array())
        .filter(|fields| fields.iter().any(|field| field == RESOLUTIONS_FIELD));
    let reclaimed = removed.map_or(0, |fields| {
        RESOLUTIONS_FIELD.len() + 2 + usize::from(fields.len() > 1)
    });
    let capacity = MAX_PROMPT_BYTES.saturating_sub(prompt_bytes + RESOLUTIONS_OVERHEAD - reclaimed);
    let mut room = capacity.min(crate::questions::QUESTION_RESOLUTIONS_MAX_BYTES);
    if let Some(archive_bytes) = packet
        .get("full_context")
        .and_then(|reference| reference["bytes"].as_u64())
    {
        // The digest and path have fixed lengths. Only the decimal size can
        // grow when the resolution array is added to the canonical archive.
        let copies = 1 + usize::from(packet.contains_key("history_index"));
        let digits = archive_bytes.to_string().len();
        while room > 0 {
            let new_size = archive_bytes + (room + RESOLUTIONS_OVERHEAD) as u64;
            if room + copies * (new_size.to_string().len() - digits) <= capacity {
                break;
            }
            room -= 1;
        }
    }
    room
}

/// Keep the wire delta and its archive consistent with the batch claimed by this turn.
pub(crate) fn include_resolutions(
    packet: &mut Map<String, Value>,
    snapshot: &mut Map<String, Value>,
    resolutions: Value,
    directory: &Path,
) -> Result<()> {
    snapshot.insert(RESOLUTIONS_FIELD.into(), resolutions.clone());
    packet.insert(RESOLUTIONS_FIELD.into(), resolutions);
    if let Some(fields) = packet
        .get_mut("context_delivery")
        .and_then(|delivery| delivery["removed_fields"].as_array_mut())
    {
        fields.retain(|field| field != RESOLUTIONS_FIELD);
    }
    if packet.contains_key("full_context") {
        let reference = archive(snapshot, directory)?;
        if let Some(history) = packet.get_mut("history_index") {
            history["source"] = reference.clone();
        }
        packet.insert("full_context".into(), reference);
    }
    Ok(())
}

/// Kept verbatim. `harness_health` and `recovery` are Rust-port additions to
/// the envelope; they are small control data and are kept too.
const CONTROL: &[&str] = &[
    "ticket",
    "job",
    "turn",
    "depth",
    "agent",
    "sender",
    "project",
    "role",
    "permission_profile",
    "allow_lead_routing",
    "allowed_child_permissions",
    "harness_capabilities",
    "selected_execution",
    "claude_route",
    "can_assign_write",
    "this_turn_can_write",
    "harness_health",
    "recovery",
    "execution_directory",
    "isolated_writers",
    "workspace",
    "scm_feedback",
    "scm_notice",
    "open_question",
    "resolved_questions",
    "checks",
    "completion_checks",
    "prerequisites",
    // Required acceptance items are never compacted away (bounded to 16 KiB).
    "requirements",
    "requirements_omitted",
];
const HISTORY: &[&str] = &["user_updates", "reports", "notes", "roster", "mcp_results", "plan"];

fn bytes(v: &Value) -> usize {
    serde_json::to_vec(v).expect("valid JSON").len()
}

fn excerpt(s: &str, budget: usize) -> Option<Value> {
    const GAP: &str = " […中段省略，见 full_context…] ";
    if budget <= GAP.len() + 2 {
        return None;
    }
    let mut n = (budget - GAP.len() - 2).min(s.len()) / 2;
    loop {
        let mut head = n;
        let mut tail = s.len() - n;
        while !s.is_char_boundary(head) {
            head -= 1;
        }
        while !s.is_char_boundary(tail) {
            tail += 1;
        }
        let result = Value::String(format!("{}{GAP}{}", &s[..head], &s[tail..]));
        if bytes(&result) <= budget {
            return Some(result);
        }
        n /= 2;
    }
}

fn preview(v: &Value, budget: usize) -> Option<Value> {
    if bytes(v) <= budget {
        return Some(v.clone());
    }
    if let Some(s) = v.as_str() {
        return excerpt(s, budget);
    }
    let source = v.as_object()?;
    let mut row = Map::new();
    for key in [
        "id",
        "seq",
        "new",
        "sender",
        "state",
        "job",
        "phase",
        "milestone",
        "role",
        "mcp",
        "skills",
        "result",
        "body",
        "objective",
        "assignment",
        "learning",
        "summary",
    ] {
        if let Some(value) = source.get(key) {
            let used = bytes(&Value::Object(row.clone())) + key.len() + 5;
            let left = budget.saturating_sub(used);
            if bytes(value) <= left {
                row.insert(key.into(), value.clone());
            } else if let Some(short) = value.as_str().and_then(|s| excerpt(s, left)) {
                row.insert(key.into(), short);
            }
        }
    }
    if row.is_empty() {
        None
    } else {
        Some(Value::Object(row))
    }
}

fn sorted_map(m: &Map<String, Value>) -> Map<String, Value> {
    let mut keys: Vec<&String> = m.keys().collect();
    keys.sort();
    keys.into_iter().map(|k| (k.clone(), sort_keys(&m[k]))).collect()
}

/// Persist the complete, canonical packet independently of its prompt view.
pub fn archive(packet: &Map<String, Value>, directory: &Path) -> Result<Value> {
    let raw = serde_json::to_vec(&sorted_map(packet))?;
    let store = directory.join("context-objects");
    fs::create_dir_all(&store)?;
    ensure!(
        store.canonicalize()?.parent() == Some(directory.canonicalize()?.as_path()),
        "上下文目录发生重定向"
    );
    let digest = format!("{:x}", Sha256::digest(&raw));
    let dest = store.join(format!("{digest}.json"));
    let mut tmp = NamedTempFile::new_in(&store)?;
    tmp.write_all(&raw)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&dest).context("无法提交上下文原文")?;
    Ok(json!({"bytes":raw.len(),"sha256":digest,"object_path":dest,"view":"按需读取原始 UTF-8 JSON，以 SHA-256 核验。"}))
}

/// Recursively sort object keys (serde_json without `preserve_order`).
pub fn sort_keys(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(sorted_map(m)),
        Value::Array(a) => Value::Array(a.iter().map(sort_keys).collect()),
        other => other.clone(),
    }
}

/// Compact `packet` so that `guide + "\n" + packet` fits in `max_bytes`.
/// The raw packet is archived under `<directory>/context-objects/<sha>.json`.
pub fn compact(
    packet: &Map<String, Value>,
    guide: &str,
    directory: &Path,
    max_bytes: usize,
) -> Result<Map<String, Value>> {
    // The native helper received the packet already key-sorted.
    let mut packet = sorted_map(packet);
    let raw = serde_json::to_vec(&packet)?;
    let budget = max_bytes.saturating_sub(guide.len() + 1);
    if raw.len() <= budget {
        return Ok(packet);
    }
    let mut out = Map::new();
    for &k in CONTROL {
        if let Some(v) = packet.get(k) {
            out.insert(k.into(), v.clone());
        }
    }
    out.insert(
        "full_context".into(),
        archive(&packet, directory)?,
    );
    if let Some(checkpoint)=packet.get("checkpoint_context") {
        out.insert("checkpoint_context_ref".into(),json!({"source_ticket":checkpoint["source_ticket"],"source_seq":checkpoint["source_seq"],"source_sha256":checkpoint["source_sha256"],"notice":checkpoint["notice"],"json_pointer":"/checkpoint_context","view":"历史分支证据存于 full_context，按需读取；不是待重放指令。"}));
    }
    for &k in HISTORY {
        out.insert(k.into(), json!([]));
    }
    // A committed reply acknowledges its entire cohort, even when the full
    // context has to live in the archive. Keep every report identity and
    // freshness flag on the wire, and spend spare space on report previews.
    let mut question_notes = Vec::new();
    if let Some(notes) = packet.get_mut("notes").and_then(Value::as_array_mut) {
        notes.retain(|note| {
            if note["question"].is_i64() { question_notes.push(note.clone()); false } else { true }
        });
    }
    let reports = packet.get("reports").and_then(Value::as_array)
        .filter(|rows| rows.iter().any(|r| r.get("new").is_some()));
    if let Some(rows) = reports {
        let minimal: Vec<_> = rows.iter().map(|r| json!({"id":r["id"],"state":r["state"],"new":r["new"]})).collect();
        out.insert("reports".into(), json!(minimal));
    }
    if let Some(rows) = packet.get("new_receipts").and_then(Value::as_array) {
        let refs: Vec<_> = rows.iter().enumerate().map(|(i,r)| {
            let mut item = json!({"id":r["id"],"job":r["job"],"turn":r["turn"],"state":r["state"]});
            if let Some(by) = r.get("by") {
                item["by"] = by.clone();
                if let Some(reason) = preview(&r["reason"], 320) { item["reason"] = reason; }
            }
            if let Some(job) = r.get("report_job") {
                item["report_job"] = job.clone();
                if let Some(index) = reports.and_then(|rows| rows.binary_search_by_key(&job.as_i64(),
                    |row| row["id"].as_i64()).ok()) {
                    item["full_context_pointer"] = json!(format!("/reports/{index}"));
                }
            } else {
                item["full_context_pointer"] = json!(format!("/new_receipts/{i}"));
            }
            item
        }).collect();
        out.insert("new_receipts".into(), json!(refs));
    }
    let reserved_history = |key: &str| key == "reports" && reports.is_some();
    let note_bytes: usize = question_notes.iter().map(|n| bytes(n) + 1).sum();
    let used = serde_json::to_vec(&out)?.len() + note_bytes;
    ensure!(used <= budget, "当前上限容不下授权范围及完整上下文引用");
    let mut left = budget - used;
    if let Some(rows) = reports {
        let share = left / 2 / rows.len();
        for (row, short) in rows.iter().zip(out["reports"].as_array_mut().expect("report array")) {
            let before = bytes(short);
            if let Some(expanded) = preview(row, before + share)
                && expanded.get("id") == row.get("id") && expanded.get("new") == row.get("new")
                && expanded.get("state") == row.get("state") {
                left -= bytes(&expanded).saturating_sub(before);
                *short = expanded;
            }
        }
    }
    let current = [
        "user_updates",
        "mcp_results",
        "project_extensions",
        "plan",
        "objective",
        "goal",
        "assignment",
        "ticket_goal",
        "ticket_objective",
        "autonomy",
        "project_knowledge",
        "checkpoint_context",
        "next_step",
        "reports",
        "notes",
        "files",
        "delegate_models",
        "previous_reply",
        "roster",
    ];
    let entries: Vec<_> = current
        .into_iter()
        .filter_map(|k| {
            if reserved_history(k) { return None; }
            let v = packet.get(k)?;
            if HISTORY.contains(&k) {
                Some((k, v.as_array()?.last()?, true))
            } else {
                Some((k, v, false))
            }
        })
        .collect();
    let count = entries.len();
    for (i, (k, v, history)) in entries.into_iter().enumerate() {
        if matches!(k, "ticket_goal" | "ticket_objective") && !out.contains_key("assignment") {
            continue;
        }
        let overhead = if history { 0 } else { k.len() + 5 };
        if let Some(part) = preview(v, (left / (count - i)).saturating_sub(overhead)) {
            left -= bytes(&part) + overhead;
            out.insert(
                k.into(),
                if history {
                    Value::Array(vec![part])
                } else {
                    part
                },
            );
        }
    }
    for &k in HISTORY {
        if reserved_history(k) { continue; }
        let Some(rows) = packet.get(k).and_then(Value::as_array) else {
            continue;
        };
        let newest = out
            .get_mut(k)
            .and_then(Value::as_array_mut)
            .expect("history keys are arrays");
        if newest.is_empty() {
            continue;
        }
        let mut earlier = vec![];
        for row in rows.iter().rev().skip(1) {
            let size = bytes(row) + 1;
            if size > left {
                break;
            }
            left -= size;
            earlier.push(row.clone());
        }
        earlier.reverse();
        earlier.append(newest);
        *newest = earlier;
    }
    if !question_notes.is_empty() {
        let notes = out["notes"].as_array_mut().expect("notes array");
        notes.append(&mut question_notes);
        notes.sort_by_key(|n| n["seq"].as_i64());
    }
    Ok(sorted_map(&out))
}
