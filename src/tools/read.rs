//! Bounded, range-aware `read_file` tool.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::session::artifacts::ARTIFACT_PREFIX;

use super::types::{ExecOptions, HeddleTool, ToolConcurrency};
use super::workspace::SharedWorkspaceBoundary;

const DEFAULT_MAX_RETURNED_LINES: usize = 200;

pub struct ReadTool;

pub struct WorkspaceReadTool(SharedWorkspaceBoundary);

pub fn create_read_tool() -> Arc<dyn HeddleTool> {
    Arc::new(ReadTool)
}

pub fn create_workspace_read_tool(boundary: SharedWorkspaceBoundary) -> Arc<dyn HeddleTool> {
    Arc::new(WorkspaceReadTool(boundary))
}

fn line_param(params: &Value, name: &str) -> Result<Option<usize>, String> {
    let Some(value) = params.get(name) else {
        return Ok(None);
    };
    let Some(value) = value.as_u64() else {
        return Err(format!("Error: {name} must be a positive integer"));
    };
    let value = usize::try_from(value)
        .map_err(|_| format!("Error: {name} is too large for this system"))?;
    if value == 0 {
        return Err(format!("Error: {name} must be at least 1"));
    }
    Ok(Some(value))
}

fn format_range_result(
    content: &str,
    start_line: usize,
    end_line: usize,
) -> Result<String, String> {
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();
    if total_lines == 0 {
        return Err("Error: cannot request a line range from an empty file".into());
    }
    if start_line > total_lines {
        return Err(format!(
            "Error: start_line {start_line} is beyond the file's last line ({total_lines})"
        ));
    }
    if end_line < start_line {
        return Err(format!(
            "Error: end_line {end_line} must be greater than or equal to start_line {start_line}"
        ));
    }

    if end_line > total_lines {
        return Err(format!(
            "Error: end_line {end_line} is beyond the file's last line ({total_lines})"
        ));
    }

    let returned_end = end_line.min(start_line + DEFAULT_MAX_RETURNED_LINES - 1);
    let truncated = returned_end < end_line;
    let returned = lines[start_line - 1..returned_end].join("\n");
    let requested = format!("{start_line}-{end_line}");
    let returned_span = format!("{start_line}-{returned_end}");
    let mut metadata = format!(
        "[read_file metadata: total_lines={total_lines}; total_bytes={}; requested_lines={requested}; returned_lines={returned_span}; truncated={truncated}",
        content.len()
    );
    if truncated {
        metadata.push_str(&format!(
            "; next_start_line={}; continue with read_file using start_line={}",
            returned_end + 1,
            returned_end + 1
        ));
    }
    metadata.push(']');
    Ok(format!("{metadata}\n{returned}"))
}

#[async_trait]
impl HeddleTool for ReadTool {
    fn concurrency_class(&self) -> ToolConcurrency {
        ToolConcurrency::ReadOnly
    }

    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a file by line range, or reopen a heddle-artifact:// path by byte range. File reads default to at most 200 lines. Set full_file=true to request an entire workspace file."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": { "type": "string", "description": "Path to the file (absolute or relative to cwd)" },
                "start_line": { "type": "integer", "minimum": 1, "description": "First line to return, inclusive and 1-based. Defaults to line 1." },
                "end_line": { "type": "integer", "minimum": 1, "description": "Last line to return, inclusive. Defaults to the last line." },
                "full_file": { "type": "boolean", "description": "Set true to deliberately return the entire file. Cannot be combined with line ranges." },
                "start_byte": { "type": "integer", "minimum": 0, "description": "Artifact only. Start at this zero-based UTF-8 byte offset (default 0)." },
                "max_bytes": { "type": "integer", "minimum": 1, "description": "Artifact only. Return up to this many bytes within the inline output budget." }
            },
            "required": ["file_path"]
        })
    }

    async fn execute(&self, params: Value, options: ExecOptions) -> String {
        let file_path = match params
            .get("file_path")
            .or_else(|| params.get("path"))
            .and_then(Value::as_str)
        {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => return "Error: missing file_path".to_string(),
        };
        if file_path.starts_with(ARTIFACT_PREFIX) {
            if ["start_line", "end_line", "full_file"]
                .iter()
                .any(|key| params.get(key).is_some())
            {
                return "Error: use byte ranges to read tool artifacts".into();
            }
            let Some(store) = &options.tool_artifacts else {
                return "Error: this turn has no tool artifact store".into();
            };
            let offset = match params.get("start_byte") {
                Some(value) => match value.as_u64() {
                    Some(offset) => offset,
                    None => return "Error: start_byte must be a nonnegative integer".into(),
                },
                None => 0,
            };
            let max_bytes = match line_param(&params, "max_bytes") {
                Ok(bytes) => bytes,
                Err(error) => return error,
            };
            return store
                .read_slice(&file_path, offset, max_bytes)
                .unwrap_or_else(|error| format!("Error: could not read tool artifact: {error}"));
        }
        if params.get("start_byte").is_some() || params.get("max_bytes").is_some() {
            return "Error: byte ranges are available for tool artifacts".into();
        }
        let full_file = match params.get("full_file") {
            Some(value) => match value.as_bool() {
                Some(value) => value,
                None => return "Error: full_file must be a boolean".to_string(),
            },
            None => false,
        };
        let start_line = match line_param(&params, "start_line") {
            Ok(value) => value,
            Err(error) => return error,
        };
        let end_line = match line_param(&params, "end_line") {
            Ok(value) => value,
            Err(error) => return error,
        };
        if full_file && (start_line.is_some() || end_line.is_some()) {
            return "Error: full_file cannot be combined with start_line or end_line".to_string();
        }

        let content = match tokio::fs::read_to_string(&file_path).await {
            Ok(content) => content,
            Err(_) => return format!("Error: Could not read file: {file_path}"),
        };
        if full_file {
            return content;
        }

        let lines: Vec<&str> = content.lines().collect();
        let has_explicit_range = start_line.is_some() || end_line.is_some();
        if !has_explicit_range && lines.len() <= DEFAULT_MAX_RETURNED_LINES {
            return content;
        }
        let start_line = start_line.unwrap_or(1);
        let end_line = end_line.unwrap_or(lines.len());
        format_range_result(&content, start_line, end_line).unwrap_or_else(|error| error)
    }
}

#[async_trait]
impl HeddleTool for WorkspaceReadTool {
    fn concurrency_class(&self) -> ToolConcurrency {
        ToolConcurrency::ReadOnly
    }

    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        ReadTool.description()
    }
    fn parameters(&self) -> Value {
        ReadTool.parameters()
    }
    async fn execute(&self, mut params: Value, options: ExecOptions) -> String {
        let raw = match params
            .get("file_path")
            .or_else(|| params.get("path"))
            .and_then(Value::as_str)
        {
            Some(path) if !path.is_empty() => path,
            _ => return "Error: missing file_path".into(),
        };
        if raw.starts_with(ARTIFACT_PREFIX) {
            return ReadTool.execute(params, options).await;
        }
        let path = match self.0.read().resolve(raw) {
            Ok(path) => path,
            Err(error) => return error.to_string(),
        };
        if params.get("file_path").is_some() {
            params["file_path"] = json!(path);
        } else {
            params["path"] = json!(path);
        }
        ReadTool.execute(params, options).await
    }
}
