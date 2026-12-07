//! write_file tool — backs up before overwrite.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::mutation::report_write;
use super::types::{ExecOptions, HeddleTool};
use super::workspace::SharedWorkspaceBoundary;
use crate::file_history::backup::backup_snapshot;

pub struct WriteTool;
pub struct WorkspaceWriteTool(SharedWorkspaceBoundary);

pub fn create_write_tool() -> Arc<dyn HeddleTool> {
    Arc::new(WriteTool)
}
pub fn create_workspace_write_tool(boundary: SharedWorkspaceBoundary) -> Arc<dyn HeddleTool> {
    Arc::new(WorkspaceWriteTool(boundary))
}

#[async_trait]
impl HeddleTool for WriteTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Write content to a file, creating parent directories if needed. Overwrites existing files."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": { "type": "string", "description": "Path to the file (absolute or relative to cwd)" },
                "content":   { "type": "string", "description": "Content to write" }
            },
            "required": ["file_path", "content"]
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
        let content = match params.get("content").and_then(Value::as_str) {
            Some(c) => c.to_string(),
            None => return "Error: missing content".to_string(),
        };

        let path = Path::new(&file_path);
        let before = match backup_snapshot(path, None) {
            Ok(before) => before,
            Err(error) => return format!("Error: backup failed: {error}"),
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = tokio::fs::create_dir_all(parent).await {
                    return format!("Error: Could not create parent dir: {e}");
                }
            }
        }
        let len = content.len();
        match tokio::fs::write(path, &content).await {
            Ok(_) => {
                report_write(
                    options.file_mutations.as_ref(),
                    path,
                    before.as_deref(),
                    content.as_bytes(),
                );
                format!("Wrote {len} bytes to {file_path}")
            }
            Err(e) => format!("Error: Could not write file: {e}"),
        }
    }
}

#[async_trait]
impl HeddleTool for WorkspaceWriteTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        WriteTool.description()
    }
    fn parameters(&self) -> Value {
        WriteTool.parameters()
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
        let Some(content) = params["content"].as_str() else {
            return "Error: missing content".into();
        };
        let result = (|| -> anyhow::Result<String> {
            use std::io::Read;
            let mut target = self.0.read().open_file(raw, true, true)?;
            let mut before = Vec::new();
            let existing = if target.created {
                None
            } else {
                target.file.read_to_end(&mut before)?;
                Some(before.as_slice())
            };
            target.replace(existing, content.as_bytes(), &options)?;
            Ok(format!(
                "Wrote {} bytes to {}",
                content.len(),
                target.path.display()
            ))
        })();
        result.unwrap_or_else(|e| {
            if e.is::<super::workspace::WorkspaceError>() {
                e.to_string()
            } else {
                format!("Error: {e}")
            }
        })
    }
}
