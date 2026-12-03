//! Tools available to the agent. Each tool is a `HeddleTool` (name, description,
//! JSON-schema parameters, `execute()`).

pub mod ask_user;
pub mod bash;
pub(crate) mod delegation;
pub mod edit;
pub mod fuzzy_match;
pub mod glob;
pub mod grep;
pub mod mutation;
pub mod read;
pub mod registry;
pub mod save_memory;
pub mod save_plan;
pub(crate) mod scheduler;
pub mod string_distance;
pub mod subagent;
pub mod subagent_event;
pub mod task_tools;
pub mod types;
pub mod web_fetch;
pub mod workspace;
pub mod write;

pub use ask_user::create_ask_user_tool;
pub use bash::{
    create_bash_tool, create_workspace_bash_tool, create_workspace_bash_tool_with_deny_paths,
    create_workspace_bash_tool_with_profile, workspace_bash_capability_context, SandboxProfile,
};
pub use edit::{create_edit_tool, create_workspace_edit_tool};
pub use glob::{create_glob_tool, create_workspace_glob_tool};
pub use grep::{create_grep_tool, create_workspace_grep_tool};
pub use read::{create_read_tool, create_workspace_read_tool};
pub use registry::ToolRegistry;
pub use save_memory::create_save_memory_tool;
pub use save_plan::create_save_plan_tool;
pub use subagent::{create_subagent_tool, SubagentOptions};
pub use task_tools::{create_create_task_tool, create_list_tasks_tool, create_update_task_tool};
pub use types::{ExecOptions, HeddleTool, ToolConcurrency};
pub use web_fetch::{create_web_fetch_tool, create_web_fetch_tool_with_options, WebFetchOptions};
pub use workspace::{SharedWorkspaceBoundary, WorkspaceBoundary};
pub use write::{create_workspace_write_tool, create_write_tool};
