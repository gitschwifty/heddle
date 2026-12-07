//! List recent sessions and look one up by id/name/most-recent.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::jsonl::load_session_meta;
use crate::config::paths::get_project_sessions_dir;

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: String,
    pub name: Option<String>,
    pub created: String,
    pub model: String,
    pub cwd: String,
    pub message_count: usize,
    pub first_user_message: Option<String>,
    pub forked_from: Option<String>,
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn list_sessions(session_dir: Option<&Path>) -> Vec<SessionInfo> {
    let dir = match session_dir {
        Some(d) => d.to_path_buf(),
        None => get_project_sessions_dir(None),
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let meta = match load_session_meta(&path) {
            Some(m) => m,
            None => continue,
        };
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut name = meta.name.clone();
        let mut message_count = 0;
        let mut first_user_message = None;
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value.get("role").is_some() {
                message_count += 1;
            }
            if value["role"] == "user" && first_user_message.is_none() {
                first_user_message = value["content"].as_str().map(|s| truncate_chars(s, 100));
            }
            if value["type"] == "session_name" {
                if let Some(n) = value["name"].as_str() {
                    name = Some(n.to_owned());
                }
            }
        }

        out.push(SessionInfo {
            id: meta.id.clone(),
            name,
            created: meta.created.clone(),
            model: meta.model.clone(),
            cwd: meta.cwd.clone(),
            message_count,
            first_user_message,
            forked_from: meta.forked_from.clone(),
        });
    }
    out.sort_by(|a, b| b.created.cmp(&a.created));
    out
}

pub fn find_session(target: Option<&str>, session_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = match session_dir {
        Some(d) => d.to_path_buf(),
        None => get_project_sessions_dir(None),
    };
    if let Some(id) = target.and_then(|t| uuid::Uuid::parse_str(t).ok()) {
        let path = dir.join(format!("{id}.jsonl"));
        if load_session_meta(&path).is_some_and(|m| Some(m.id.as_str()) == target) {
            return Some(path);
        }
    }
    let headers = super::jsonl::load_all_session_metas(&dir);
    let Some(target) = target.map(str::trim).filter(|s| !s.is_empty()) else {
        return headers
            .into_iter()
            .max_by(|a, b| a.0.created.cmp(&b.0.created))
            .map(|(_, path)| path);
    };
    if let Some((_, path)) = headers
        .iter()
        .find(|(m, _)| m.id == target)
        .or_else(|| headers.iter().find(|(m, _)| m.id.starts_with(target)))
    {
        return Some(path.clone());
    }
    for (meta, path) in headers {
        let mut name = meta.name;
        if let Ok(file) = std::fs::File::open(&path) {
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if value["type"] == "session_name" {
                        if let Some(updated) = value["name"].as_str() {
                            name = Some(updated.to_owned());
                        }
                    }
                }
            }
        }
        if name.as_deref() == Some(target) {
            return Some(path);
        }
    }
    None
}

/// Find an exact delegated tool call in this workspace, including older turns.
pub(crate) fn delegated_response(id: &str) -> anyhow::Result<String> {
    let mut found = None;
    for (meta, path) in super::jsonl::load_all_session_metas(&get_project_sessions_dir(None)) {
        if Path::new(&meta.cwd) != std::env::current_dir()? {
            continue;
        }
        if let (Ok(child_id), Ok(parent_id)) =
            (uuid::Uuid::parse_str(id), uuid::Uuid::parse_str(&meta.id))
        {
            let child_path = path
                .parent()
                .unwrap_or(Path::new("."))
                .join("subagents")
                .join(parent_id.to_string())
                .join(format!("{child_id}.jsonl"));
            if let Ok(child) = std::fs::File::open(child_path) {
                for line in BufReader::new(child).lines() {
                    let row: Value = serde_json::from_str(&line?)?;
                    if row["type"] == "subagent_complete" {
                        if let Some(text) = row["handoff"]["summary"]
                            .as_str()
                            .or_else(|| row["handoff"]["error"].as_str())
                        {
                            return Ok(text.to_owned());
                        }
                    }
                }
            }
        }
        let mut delegated = false;
        for line in BufReader::new(std::fs::File::open(path)?).lines() {
            let Ok(value) = serde_json::from_str::<Value>(&line?) else {
                continue;
            };
            if value["role"] == "assistant" {
                delegated = value["tool_calls"].as_array().is_some_and(|calls| {
                    calls
                        .iter()
                        .any(|c| c["id"] == id && c["function"]["name"] == "subagent")
                });
            }
            if delegated && value["role"] == "tool" && value["tool_call_id"] == id {
                anyhow::ensure!(found.is_none(), "ambiguous delegated response ID");
                found = value["content"].as_str().map(str::to_owned);
            }
        }
    }
    found.ok_or_else(|| anyhow::anyhow!("delegated response not found"))
}
