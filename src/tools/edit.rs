//! edit_file tool — exact unique match with fuzzy fallback.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::fuzzy_match::{cascading_match, find_closest_match};
use super::mutation::report_write;
use super::types::{ExecOptions, HeddleTool};
use super::workspace::SharedWorkspaceBoundary;
use crate::file_history::backup::backup_snapshot;

pub struct EditTool;
pub struct WorkspaceEditTool(SharedWorkspaceBoundary);

pub fn create_edit_tool() -> Arc<dyn HeddleTool> {
    Arc::new(EditTool)
}
pub fn create_workspace_edit_tool(boundary: SharedWorkspaceBoundary) -> Arc<dyn HeddleTool> {
    Arc::new(WorkspaceEditTool(boundary))
}

#[async_trait]
impl HeddleTool for EditTool {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Replace occurrences of old_string with new_string in a file. By default, old_string must appear exactly once (unique match). Set replace_all to true to replace every occurrence."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path":   { "type": "string", "description": "Path to the file (absolute or relative to cwd)" },
                "old_string":  { "type": "string", "description": "The text to find" },
                "new_string":  { "type": "string", "description": "The replacement text" },
                "replace_all": { "type": "boolean", "description": "Replace all occurrences" }
            },
            "required": ["file_path", "old_string", "new_string"]
        })
    }

    async fn execute(&self, params: Value, options: ExecOptions) -> String {
        let file_path = match params
            .get("file_path")
            .or_else(|| params.get("path"))
            .and_then(Value::as_str)
        {
            Some(p) => p.to_string(),
            None => return "Error: missing file_path".to_string(),
        };
        let path = Path::new(&file_path);
        let content = match tokio::fs::read_to_string(path).await {
            Ok(c) => c,
            Err(_) => return format!("Error: File not found: {file_path}"),
        };

        match replacement(&params, &content, &file_path) {
            Ok((updated, message)) => write_edit(path, &updated, &options)
                .await
                .err()
                .unwrap_or(message),
            Err(error) => error,
        }
    }
}

fn replacement(params: &Value, content: &str, file_path: &str) -> Result<(String, String), String> {
    let old_string = match params.get("old_string").and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None => return Err("Error: missing old_string".into()),
    };
    let new_string = match params.get("new_string").and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None => return Err("Error: missing new_string".into()),
    };
    let replace_all = params
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if content.contains(&old_string) {
        if replace_all {
            let count = content.matches(&old_string).count();
            let updated = content.replace(&old_string, &new_string);
            return Ok((
                updated,
                format!("Replaced {count} occurrences in {file_path}"),
            ));
        }
        // Unique-match check
        let first_idx = content.find(&old_string).unwrap();
        let second_idx = content
            [first_idx + old_string.chars().next().map(char::len_utf8).unwrap_or(0)..]
            .find(&old_string);
        if second_idx.is_some() {
            return Err(format!(
                    "Error: old_string is not unique in {file_path} (found multiple matches). Use replace_all: true to replace all, or provide more context."
                ));
        }
        let updated = content.replacen(&old_string, &new_string, 1);
        return Ok((updated, format!("Applied edit to {file_path}")));
    }

    // Exact match failed — try fuzzy
    if let Some(fuzzy) = cascading_match(&content, &old_string) {
        if fuzzy.level > 0 {
            let level_names = [
                "exact",
                "whitespace-normalized",
                "indent-flexible",
                "line-fuzzy",
            ];
            let mut updated = String::new();
            updated.push_str(&content[..fuzzy.start_index]);
            updated.push_str(&new_string);
            updated.push_str(&content[fuzzy.start_index + fuzzy.matched_text.len()..]);
            return Ok((
                updated,
                format!(
                    "Applied edit to {file_path} ({} match)",
                    level_names[fuzzy.level as usize]
                ),
            ));
        }
    }

    if let Some(closest) = find_closest_match(&content, &old_string) {
        return Err(format!(
            "Error: old_string not found in {file_path}. Closest match near line {}:\n{}",
            closest.line, closest.snippet
        ));
    }
    Err(format!("Error: old_string not found in {file_path}"))
}

async fn write_edit(path: &Path, updated: &str, options: &ExecOptions) -> Result<(), String> {
    let before =
        backup_snapshot(path, None).map_err(|error| format!("Error: backup failed: {error}"))?;
    tokio::fs::write(path, updated)
        .await
        .map_err(|error| format!("Error: Could not write file: {error}"))?;
    report_write(
        options.file_mutations.as_ref(),
        path,
        before.as_deref(),
        updated.as_bytes(),
    );
    Ok(())
}

#[async_trait]
impl HeddleTool for WorkspaceEditTool {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        EditTool.description()
    }
    fn parameters(&self) -> Value {
        EditTool.parameters()
    }
    async fn execute(&self, params: Value, options: ExecOptions) -> String {
        let raw = match params
            .get("file_path")
            .or_else(|| params.get("path"))
            .and_then(Value::as_str)
        {
            Some(path) => path,
            None => return "Error: missing file_path".into(),
        };
        use std::io::Read;
        let mut target = match self.0.read().open_file(raw, true, false) {
            Ok(file) => file,
            Err(e) if e.is::<super::workspace::WorkspaceError>() => return e.to_string(),
            Err(e) => return format!("Error: {e}"),
        };
        let mut content = String::new();
        if let Err(e) = target.file.read_to_string(&mut content) {
            return format!("Error: {e}");
        }
        let (updated, message) =
            match replacement(&params, &content, &target.path.to_string_lossy()) {
                Ok(edit) => edit,
                Err(e) => return e,
            };
        match target.replace(Some(content.as_bytes()), updated.as_bytes(), &options) {
            Ok(()) => message,
            Err(e) => format!("Error: {e}"),
        }
    }
}
