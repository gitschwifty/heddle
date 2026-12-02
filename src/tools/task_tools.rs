//! Task tracking tools (create_task / update_task / list_tasks).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::types::{ExecOptions, HeddleTool, ToolConcurrency};
use crate::tasks::storage::{
    create_task_at, format_tasks_summary, get_tasks_path, load_tasks_at, update_task_at, TaskUpdate,
};
use crate::tasks::types::TaskStatus;

pub struct CreateTaskTool {
    session_id: String,
    path: PathBuf,
}

pub fn create_create_task_tool(
    session_id: String,
    project_path: Option<String>,
) -> Arc<dyn HeddleTool> {
    Arc::new(CreateTaskTool {
        session_id,
        path: get_tasks_path(project_path.as_deref()),
    })
}

pub(crate) fn task_tools(session_id: &str, path: PathBuf) -> [Arc<dyn HeddleTool>; 3] {
    [
        Arc::new(CreateTaskTool {
            session_id: session_id.into(),
            path: path.clone(),
        }),
        Arc::new(UpdateTaskTool { path: path.clone() }),
        Arc::new(ListTasksTool {
            session_id: session_id.into(),
            path,
        }),
    ]
}

#[async_trait]
impl HeddleTool for CreateTaskTool {
    fn name(&self) -> &str {
        "create_task"
    }
    fn description(&self) -> &str {
        "Create a new task to track work across sessions. Tasks persist through context compaction."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title":   { "type": "string", "description": "Title of the task" },
                "details": { "type": "string", "description": "Additional details about the task" }
            },
            "required": ["title"]
        })
    }

    async fn execute(&self, params: Value, _options: ExecOptions) -> String {
        let title = match params.get("title").and_then(Value::as_str) {
            Some(t) => t.to_string(),
            None => return "Error: missing title".to_string(),
        };
        let details = params
            .get("details")
            .and_then(Value::as_str)
            .map(String::from);
        match create_task_at(&title, &self.session_id, &self.path, details.as_deref()) {
            Ok(task) => format!(
                "Created task: {:?} (id: {}, status: {})",
                task.title,
                task.id,
                task.status.as_str()
            ),
            Err(e) => format!("Error: {e}"),
        }
    }
}

pub struct UpdateTaskTool {
    path: PathBuf,
}

pub fn create_update_task_tool(project_path: Option<String>) -> Arc<dyn HeddleTool> {
    Arc::new(UpdateTaskTool {
        path: get_tasks_path(project_path.as_deref()),
    })
}

#[async_trait]
impl HeddleTool for UpdateTaskTool {
    fn name(&self) -> &str {
        "update_task"
    }
    fn description(&self) -> &str {
        "Update an existing task's status, title, or details."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id":      { "type": "string", "description": "ID of the task to update" },
                "status":  { "type": "string", "enum": ["pending", "in_progress", "done", "blocked"] },
                "title":   { "type": "string" },
                "details": { "type": "string" }
            },
            "required": ["id"]
        })
    }

    async fn execute(&self, params: Value, _options: ExecOptions) -> String {
        let id = match params.get("id").and_then(Value::as_str) {
            Some(i) => i.to_string(),
            None => return "Error: missing id".to_string(),
        };
        let status = params
            .get("status")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<TaskStatus>().ok());
        let title = params
            .get("title")
            .and_then(Value::as_str)
            .map(String::from);
        let details = params
            .get("details")
            .and_then(Value::as_str)
            .map(String::from);
        match update_task_at(
            &id,
            TaskUpdate {
                status,
                title,
                details,
            },
            &self.path,
        ) {
            Ok(task) => format!(
                "Updated task: {:?} (id: {}, status: {})",
                task.title,
                task.id,
                task.status.as_str()
            ),
            Err(e) => format!("Error: {e}"),
        }
    }
}

pub struct ListTasksTool {
    session_id: String,
    path: PathBuf,
}

pub fn create_list_tasks_tool(
    session_id: String,
    project_path: Option<String>,
) -> Arc<dyn HeddleTool> {
    Arc::new(ListTasksTool {
        session_id,
        path: get_tasks_path(project_path.as_deref()),
    })
}

#[async_trait]
impl HeddleTool for ListTasksTool {
    fn concurrency_class(&self) -> ToolConcurrency {
        ToolConcurrency::ReadOnly
    }

    fn name(&self) -> &str {
        "list_tasks"
    }
    fn description(&self) -> &str {
        "List all tracked tasks, grouped by status."
    }
    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    async fn execute(&self, _params: Value, _options: ExecOptions) -> String {
        let tasks = load_tasks_at(&self.path);
        format_tasks_summary(&tasks, &self.session_id)
    }
}
