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

fn range_result(
    mut file: std::fs::File,
    start: Option<usize>,
    end: Option<usize>,
    full: bool,
) -> anyhow::Result<String> {
    use std::io::Read;
    let start_line = start.unwrap_or(1);
    let retain_end = end
        .unwrap_or(usize::MAX)
        .min(start_line.saturating_add(DEFAULT_MAX_RETURNED_LINES - 1));
    let mut selected = Vec::new();
    let mut buf = [0u8; 32 * 1024 + 4];
    let mut carry = 0;
    let mut terminated = true;
    let mut complete_lines = 0usize;
    let mut total_bytes = 0usize;
    loop {
        let count = file.read(&mut buf[carry..])?;
        if count == 0 {
            anyhow::ensure!(carry == 0, "incomplete UTF-8 at EOF");
            break;
        }
        total_bytes += count;
        let size = carry + count;
        let valid = match std::str::from_utf8(&buf[..size]) {
            Ok(_) => size,
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(e) => return Err(e.into()),
        };
        for part in buf[..valid].split_inclusive(|&byte| byte == b'\n') {
            let line = complete_lines + 1;
            if full || (start_line..=retain_end).contains(&line) {
                anyhow::ensure!(
                    part.len() <= 16 * 1024 * 1024 - selected.len(),
                    "selected file content exceeds 16 MiB byte budget"
                );
                selected.extend_from_slice(part);
            }
            terminated = part.ends_with(b"\n");
            complete_lines += usize::from(terminated);
        }
        buf.copy_within(valid..size, 0);
        carry = size - valid;
    }
    let total_lines = complete_lines + usize::from(!terminated);
    let content = String::from_utf8(selected)?;
    if full || (start.is_none() && end.is_none() && total_lines <= DEFAULT_MAX_RETURNED_LINES) {
        return Ok(content);
    }
    let end_line = end.unwrap_or(total_lines);
    if total_lines == 0 {
        anyhow::bail!("cannot request a line range from an empty file");
    }
    if start_line > total_lines {
        anyhow::bail!("start_line {start_line} is beyond the file's last line ({total_lines})");
    }
    if end_line < start_line {
        anyhow::bail!(
            "end_line {end_line} must be greater than or equal to start_line {start_line}"
        );
    }

    if end_line > total_lines {
        anyhow::bail!("end_line {end_line} is beyond the file's last line ({total_lines})");
    }

    let returned_end = end_line.min(start_line.saturating_add(DEFAULT_MAX_RETURNED_LINES - 1));
    let truncated = returned_end < end_line;
    let returned = content.lines().collect::<Vec<_>>().join("\n");
    let requested = format!("{start_line}-{end_line}");
    let returned_span = format!("{start_line}-{returned_end}");
    let mut metadata = format!(
        "[read_file metadata: total_lines={total_lines}; total_bytes={}; requested_lines={requested}; returned_lines={returned_span}; truncated={truncated}",
        total_bytes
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
        read_file(params, options, None).await
    }
}

async fn read_file(
    params: Value,
    options: ExecOptions,
    boundary: Option<SharedWorkspaceBoundary>,
) -> String {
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

    tokio::task::spawn_blocking(move || {
        let file = match boundary {
            Some(boundary) => boundary
                .read()
                .open_file(&file_path, false, false)
                .map(|target| target.file),
            None => std::fs::File::open(&file_path).map_err(anyhow::Error::from),
        };
        file.and_then(|file| range_result(file, start_line, end_line, full_file))
            .unwrap_or_else(|e| {
                if e.is::<super::workspace::WorkspaceError>() {
                    e.to_string()
                } else {
                    format!("Error: Could not read file: {file_path}: {e}")
                }
            })
    })
    .await
    .unwrap_or_else(|e| format!("Error: file reader failed: {e}"))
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
    async fn execute(&self, params: Value, options: ExecOptions) -> String {
        read_file(params, options, Some(self.0.clone())).await
    }
}
