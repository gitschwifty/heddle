//! JSONL session persistence — meta header, message-per-line, context markers.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::observation::{ProviderCall, ProviderCallStatus, ProviderTurn};
use crate::types::Message;

pub const CONTEXT_RESET_MARKER_TYPE: &str = "context_reset";
pub const ROUTED_MODEL_MARKER_TYPE: &str = "routed_model";
pub const PROVIDER_USAGE_MARKER_TYPE: &str = "provider_usage";
const PROVIDER_CALL_MARKER: &str = "provider_call";
const PROVIDER_TURN_MARKER: &str = "provider_turn";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    pub cwd: String,
    pub model: String,
    pub created: String,
    pub heddle_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// Catch-all for unknown extra fields, preserved on round-trip.
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn append_line(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(value)?;
    writeln!(file, "{line}")?;
    Ok(())
}

pub fn write_session_meta(path: &Path, meta: &SessionMeta) -> Result<()> {
    let v = serde_json::to_value(meta)?;
    append_line(path, &v)
}

pub fn append_message(path: &Path, message: &Message) -> Result<()> {
    let mut v = serde_json::to_value(message)?;
    if let Value::Object(map) = &mut v {
        map.insert("timestamp".into(), Value::String(Utc::now().to_rfc3339()));
    }
    append_line(path, &v)
}

pub fn append_context_marker(path: &Path, marker: &Value) -> Result<()> {
    append_line(path, marker)
}

/// Records the provider-reported model immediately before its assistant reply.
/// This is transcript metadata, not a model message, so it is ignored when a
/// session is resumed and never sent back to the provider.
pub fn append_routed_model_marker(path: &Path, model: &str) -> Result<()> {
    append_context_marker(
        path,
        &serde_json::json!({
            "type": ROUTED_MODEL_MARKER_TYPE,
            "model": model,
            "timestamp": Utc::now().to_rfc3339(),
        }),
    )
}

/// Persist only normalized, safe provider-call facts.  The caller supplies a
/// typed record; raw responses, request payloads, and credentials never enter
/// the transcript.
pub fn append_provider_usage_marker<T: Serialize>(path: &Path, usage: &T) -> Result<()> {
    append_provider_marker(path, PROVIDER_USAGE_MARKER_TYPE, usage)
}

fn append_provider_marker(path: &Path, kind: &str, data: &impl Serialize) -> Result<()> {
    let mut marker = serde_json::to_value(data)?;
    if let Value::Object(ref mut fields) = marker {
        fields.insert("type".into(), Value::String(kind.into()));
        fields.insert("timestamp".into(), Value::String(Utc::now().to_rfc3339()));
    }
    append_context_marker(path, &marker)
}

pub(crate) fn append_provider_call(path: &Path, call: &ProviderCall) -> Result<()> {
    append_provider_marker(path, PROVIDER_CALL_MARKER, call)
}

pub(crate) fn append_provider_turn(path: &Path, turn: &ProviderTurn) -> Result<()> {
    append_provider_marker(path, PROVIDER_TURN_MARKER, turn)
}

fn scan_provider_calls(
    path: &Path,
    mut on_call: impl FnMut(ProviderCall),
    mut on_turn: impl FnMut(ProviderTurn),
) -> Result<()> {
    use std::io::{BufRead, BufReader};

    let file = std::fs::File::open(path)?;
    for line in BufReader::new(file).lines() {
        let line = line?;
        let value: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            // Legacy transcripts can contain unrelated invalid lines. Report
            // corrupt telemetry records written by our marker serializer.
            Err(error)
                if line.contains(r#""type":"provider_call""#)
                    || line.contains(r#""type":"provider_turn""#) =>
            {
                return Err(error.into());
            }
            Err(_) => continue,
        };
        match value.get("type").and_then(Value::as_str) {
            Some(PROVIDER_CALL_MARKER) => on_call(serde_json::from_value(value)?),
            Some(PROVIDER_TURN_MARKER) => on_turn(serde_json::from_value(value)?),
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn load_provider_call_status(path: &Path) -> Result<ProviderCallStatus> {
    let mut status = ProviderCallStatus::default();
    scan_provider_calls(
        path,
        |call| status.latest = Some(call),
        |turn| status.turn = Some(turn),
    )?;
    Ok(status)
}

pub(crate) fn load_provider_call_history(path: &Path, turn_id: &str) -> Result<Vec<ProviderCall>> {
    let mut calls = Vec::new();
    scan_provider_calls(
        path,
        |call| {
            if turn_id.is_empty() || call.turn_id == turn_id {
                calls.push(call);
            }
        },
        |_| {},
    )?;
    Ok(calls)
}

pub fn load_session(path: &Path) -> Vec<Message> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let mut messages = Vec::new();
    for value in content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        if value.get("type").and_then(Value::as_str) == Some(CONTEXT_RESET_MARKER_TYPE) {
            messages.clear();
            continue;
        }
        if value.get("role").is_some() {
            if let Ok(message) = serde_json::from_value::<Message>(value) {
                messages.push(message);
            }
        }
    }
    super::history::recover_interrupted_tools(&mut messages);
    messages
}

pub fn load_session_meta(path: &Path) -> Option<SessionMeta> {
    let mut header = String::new();
    BufReader::new(std::fs::File::open(path).ok()?)
        .read_line(&mut header)
        .ok()?;
    let first_line = header.trim();
    if first_line.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(first_line).ok()?;
    if v.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    serde_json::from_value(v).ok()
}

pub fn load_all_session_metas(session_dir: &Path) -> Vec<(SessionMeta, PathBuf)> {
    let entries = match std::fs::read_dir(session_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(meta) = load_session_meta(&path) {
            out.push((meta, path));
        }
    }
    out
}

#[derive(Debug, thiserror::Error)]
#[error("session not found")]
pub(crate) struct MissingSession;

/// ACP accepts exact, workspace-owned session IDs. Interactive resume also
/// accepts names and prefixes, which must never select an ACP transcript.
pub(crate) fn acp_history(
    path: &Path,
    sid: &str,
    cwd: &Path,
    active_context: bool,
) -> Result<(SessionMeta, Vec<Message>)> {
    let mut messages = Vec::new();
    let meta = visit_acp_history(path, sid, cwd, |message| {
        match message {
            Some(message) => messages.push(message),
            None if active_context => messages.clear(),
            None => {}
        }
        Ok(())
    })?;
    Ok((meta, messages))
}

/// Emit complete history in file order, repairing interrupted tool batches
/// before the next non-tool message or context reset. None denotes a reset.
pub(crate) fn visit_acp_history(
    path: &Path,
    sid: &str,
    cwd: &Path,
    mut emit: impl FnMut(Option<Message>) -> Result<()>,
) -> Result<SessionMeta> {
    use anyhow::{ensure, Context};
    use std::io::{BufRead, BufReader};
    ensure!(
        uuid::Uuid::parse_str(sid)?.to_string() == sid,
        "invalid session ID"
    );
    ensure!(
        path.symlink_metadata()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    anyhow::Error::new(MissingSession)
                } else {
                    e.into()
                }
            })?
            .file_type()
            .is_file(),
        "expected a regular session file"
    );
    let mut lines = BufReader::new(std::fs::File::open(path)?).lines();
    let header = lines.next().context("missing session metadata")??;
    let meta: SessionMeta = serde_json::from_str(&header)?;
    ensure!(
        meta.kind == "session_meta"
            && meta.id == sid
            && Path::new(&meta.cwd).is_absolute()
            && Path::new(&meta.cwd).canonicalize()? == cwd,
        "session identity or workspace mismatch"
    );
    let mut pending = Vec::<crate::types::ToolCall>::new();
    let flush = |pending: &mut Vec<crate::types::ToolCall>,
                 emit: &mut dyn FnMut(Option<Message>) -> Result<()>|
     -> Result<()> {
        for call in pending.drain(..) {
            emit(Some(Message::Tool(
                super::history::interrupted_tool_result(&call),
            )))?;
        }
        Ok(())
    };
    for (index, line) in lines.enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&line)
            .with_context(|| format!("invalid session record at line {}", index + 2))?;
        if value.get("role").is_some() {
            let message: Message = serde_json::from_value(value)
                .with_context(|| format!("invalid message at line {}", index + 2))?;
            match &message {
                Message::Tool(tool) => pending.retain(|call| call.id != tool.tool_call_id),
                other => {
                    flush(&mut pending, &mut emit)?;
                    if let Message::Assistant(assistant) = other {
                        pending = assistant.tool_calls.clone().unwrap_or_default();
                    }
                }
            }
            emit(Some(message))?;
        } else if value["type"] == CONTEXT_RESET_MARKER_TYPE {
            flush(&mut pending, &mut emit)?;
            emit(None)?;
        } else {
            ensure!(
                value["type"].is_string(),
                "unrecognized session record at line {}",
                index + 2
            );
        }
    }
    flush(&mut pending, &mut emit)?;
    Ok(meta)
}
