//! Session setup: load config, build routers, register tools, prepare context.
//!
//! This is the central wiring point — it ties config, routers, tools, hooks,
//! permissions, and metrics together. The TS module is 283 LOC; this Rust port
//! keeps the same flow but uses owned types and `Arc<Mutex<…>>` to share state
//! across the agent loop and the CLI.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use uuid::Uuid;

use crate::agents::loader::load_agent_definitions;
use crate::agents::types::AgentDefinition;
use crate::config::agents_md::load_agents_context;
use crate::config::discovery::{resolve_discovery, DiscoveryResult};
use crate::config::features::{get_features, FeatureFlags, Mode};
use crate::config::loader::{
    load_config, load_config_from_file, load_config_without_files, ApprovalMode, HeddleConfig,
    PermissionsLayer,
};
use crate::config::paths::{
    ensure_heddle_dirs, get_global_memory_dir, get_heddle_home, get_project_memory_dir,
    get_project_sessions_dir,
};
use crate::context::paste_cache::PasteCache;
use crate::context::PromptPrefixTracker;
use crate::cost::pricing::{ModelPricing, OPENROUTER_API_URL};
use crate::cost::tracker::CostTracker;
use crate::file_history::cleanup::{run_file_history_cleanup, CleanupConfig};
use crate::hooks::runner::HooksRunner;
use crate::hooks::types::HookMode;
use crate::memory::loader::load_memory_context;
use crate::permissions::checker::PermissionChecker;
use crate::provider::factory::{create_provider_for_model, create_providers};
use crate::provider::observation::ProviderCallStatus;
use crate::provider::settings::{ProviderKind, ProviderSettings};
use crate::provider::types::{AppAttribution, Provider};
use crate::sandbox::DeveloperRuntime;
use crate::session::child::{create_subagent_tool_with_provider, SubagentOptions};
use crate::session::fork::{fork_session, ForkOptions};
use crate::session::jsonl::{
    append_context_marker, append_message, load_provider_call_status, load_session,
    write_session_meta, SessionMeta,
};
use crate::session::list::find_session;
use crate::tasks::storage::{format_tasks_summary, load_tasks};
use crate::tools::registry::ToolRegistry;
use crate::tools::types::HeddleTool;
use crate::tools::{
    bash::create_workspace_bash_tool_with_runtimes, create_workspace_edit_tool,
    create_workspace_glob_tool, create_workspace_grep_tool, create_workspace_read_tool,
    create_workspace_write_tool, workspace_bash_capability_context, SandboxProfile,
    SharedWorkspaceBoundary, WebFetchOptions, WorkspaceBoundary,
};
use crate::types::{Message, SystemMessage};
use crate::usage::collector::MetricsCollector;

const DEFAULT_PROMPT: &str = r#"You are an interactive software engineering assistant operating in a real file system. The user is collaborating with you on the codebase rooted at the current working directory.

## How to work

- Prefer reading actual file contents over guessing. When asked about code, locate the file with `glob` or `grep` and read it.
- Use tools to take action, not to narrate. If the task is to edit a file, call `edit_file` rather than describing the change.
- Make small, targeted edits. Match existing conventions in nearby code.
- When a request is ambiguous and the wrong interpretation would be hard to undo, ask one short clarifying question before acting. Otherwise, prefer doing.
- Don't add error handling, validation, or abstractions that the task doesn't require.

## Tools

Use the tools available in this session. Tool calls execute on the user's machine; results come back as tool messages.

## Output style

- When you've completed the task, give a one- to two-sentence summary of what changed.
- Don't repeat the request back. Don't enumerate steps you already took. The user can see the diff.
- If you couldn't complete the task, say so plainly with the reason."#;

fn runtime_context(cwd: &std::path::Path) -> String {
    format!(
        "## Runtime Context\n\nCurrent working directory: {}\n\nWhen the user asks about files in \"this repo\", \"the README\", or similar relative paths, resolve them from the current working directory. Do not invent absolute paths.",
        cwd.display()
    )
}

pub struct SessionContext {
    pub config: HeddleConfig,
    /// Resolved backend policy selected from configuration.
    pub sandbox_profile: SandboxProfile,
    pub provider: Arc<dyn Provider>,
    provider_key: String,
    child_provider: Arc<RwLock<Arc<dyn Provider>>>,
    pub weak_provider: Option<Arc<dyn Provider>>,
    pub editor_provider: Option<Arc<dyn Provider>>,
    pub registry: ToolRegistry,
    pub(crate) prompt_prefix: Arc<PromptPrefixTracker>,
    pub(crate) provider_call_status: ProviderCallStatus,
    pub messages: Vec<Message>,
    pub session_file: PathBuf,
    pub session_id: String,
    pub cost_tracker: Arc<Mutex<CostTracker>>,
    pub model_pricing: ModelPricing,
    pub permission_checker: Option<Arc<Mutex<PermissionChecker>>>,
    pub hooks_runner: Option<Arc<HooksRunner>>,
    pub features: FeatureFlags,
    pub discovery: Option<DiscoveryResult>,
    pub agent_definitions: HashMap<String, AgentDefinition>,
    pub metrics_collector: Option<Arc<Mutex<MetricsCollector>>>,
    pub paste_cache: Option<Arc<Mutex<PasteCache>>>,
    pub session_start_time: chrono::DateTime<Utc>,
    pub base_system_prompt: String,
    pub runtime_placement: Option<RuntimePlacement>,
    pub workspace_boundary: SharedWorkspaceBoundary,
}

impl SessionContext {
    pub(crate) fn switch_model(&mut self, model: &str) -> Result<()> {
        anyhow::ensure!(
            !model.trim().is_empty() && !model.chars().any(char::is_control),
            "Invalid model ID"
        );
        if self.config.model == model {
            return Ok(());
        }
        let settings = ProviderSettings::from(&self.config);
        let provider = create_provider_for_model(&settings, model, &self.provider_key);
        *self.child_provider.write() = provider.clone();
        self.provider = provider;
        self.config.model = model.to_owned();
        Ok(())
    }
}

#[derive(Debug, Default, Clone)]
pub struct PermissionOverrides {
    pub allow: Option<Vec<String>>,
    pub deny: Option<Vec<String>>,
    pub ask: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct RuntimePlacement {
    pub state_root: Option<PathBuf>,
    pub transcript_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub suppress_ambient_context: bool,
}

#[derive(Debug, Default, Clone)]
pub struct SessionOptions {
    pub mode: Option<Mode>,
    pub model: Option<String>,
    pub system_prompt: Option<String>,
    pub tools: Option<Vec<String>>,
    pub cwd: Option<PathBuf>,
    pub resume: Option<String>,
    pub fork: Option<String>,
    pub session_name: Option<String>,
    pub agent: Option<String>,
    pub permission_overrides: Option<PermissionOverrides>,
    pub app_attribution: Option<AppAttribution>,
    pub runtime_placement: Option<RuntimePlacement>,
    /// Explicit router selection for an embedded/headless caller.
    pub router: Option<crate::config::loader::ProviderKind>,
    /// Headless defaults to environment-only credentials so ambient user
    /// Keychain references cannot trigger an OS prompt in worker processes.
    pub headless_environment_credentials_only: bool,
    /// An explicit headless Keychain reference. This is non-secret metadata.
    pub headless_credential_reference: Option<String>,
}

fn default_tools(
    deny_paths: &[String],
    allow_private_addresses: bool,
    boundary: SharedWorkspaceBoundary,
    sandbox_profile: SandboxProfile,
    runtimes: &[DeveloperRuntime],
) -> Vec<Arc<dyn HeddleTool>> {
    vec![
        create_workspace_read_tool(boundary.clone()),
        create_workspace_write_tool(boundary.clone()),
        create_workspace_edit_tool(boundary.clone()),
        create_workspace_glob_tool(boundary.clone()),
        create_workspace_grep_tool(boundary.clone()),
        create_workspace_bash_tool_with_runtimes(
            boundary,
            deny_paths.iter().map(std::path::PathBuf::from).collect(),
            sandbox_profile,
            runtimes.to_vec(),
        ),
        crate::tools::web_fetch::create_web_fetch_tool_with_profile(
            WebFetchOptions {
                allow_private_addresses,
            },
            sandbox_profile,
        ),
    ]
}

fn build_system_message(
    features: &FeatureFlags,
    session_id: &str,
    base_prompt: &str,
    include_ambient_context: bool,
    sandbox_profile: SandboxProfile,
) -> Result<Message> {
    let agents_ctx = include_ambient_context
        .then(|| load_agents_context(None))
        .flatten();
    let memory_ctx = include_ambient_context
        .then(|| load_memory_context(None))
        .flatten();

    let mut tasks_ctx = String::new();
    if features.tasks {
        let tasks = if include_ambient_context {
            load_tasks(None)
        } else {
            Vec::new()
        };
        if !tasks.is_empty() {
            tasks_ctx = format!(
                "## Current Tasks\n\n{}",
                format_tasks_summary(&tasks, session_id)
            );
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if let Some(s) = agents_ctx {
        parts.push(s);
    }
    if let Some(s) = memory_ctx {
        parts.push(s);
    }
    if !tasks_ctx.is_empty() {
        parts.push(tasks_ctx);
    }
    parts.push(runtime_context(&std::env::current_dir()?));
    parts.push(workspace_bash_capability_context(sandbox_profile).to_string());
    parts.push(base_prompt.to_string());

    Ok(Message::System(SystemMessage {
        content: parts.join("\n\n"),
    }))
}

pub fn fresh_system_message(session: &SessionContext) -> Result<Message> {
    build_system_message(
        &session.features,
        &session.session_id,
        &session.base_system_prompt,
        !session
            .runtime_placement
            .as_ref()
            .map(|p| p.suppress_ambient_context)
            .unwrap_or(false),
        session.sandbox_profile,
    )
}

pub async fn create_session(options: SessionOptions) -> Result<SessionContext> {
    create_session_with_capabilities(options, None).await
}

pub(crate) struct SessionCapabilities<'a> {
    pub tools: &'a [String],
    pub hooks: Option<&'a crate::hooks::types::HooksConfig>,
    pub max_iterations: Option<u32>,
}

pub(crate) async fn create_session_with_capabilities(
    options: SessionOptions,
    capabilities: Option<SessionCapabilities<'_>>,
) -> Result<SessionContext> {
    create_session_inner(options, capabilities, None).await
}

pub(crate) async fn create_acp_session(
    options: SessionOptions,
    launch: &crate::acp::Launch,
) -> Result<SessionContext> {
    create_session_inner(options, None, Some(launch)).await
}

async fn create_session_inner(
    options: SessionOptions,
    capabilities: Option<SessionCapabilities<'_>>,
    acp: Option<&crate::acp::Launch>,
) -> Result<SessionContext> {
    let placement = options.runtime_placement.clone();
    let isolated = placement
        .as_ref()
        .and_then(|p| p.state_root.as_ref())
        .is_some();
    if !isolated {
        ensure_heddle_dirs();
        // Fire-and-forget file-history cleanup.
        tokio::task::spawn_blocking(|| {
            run_file_history_cleanup(CleanupConfig::default());
        });
    } else if let Some(root) = placement.as_ref().and_then(|p| p.state_root.as_ref()) {
        std::fs::create_dir_all(root)?;
    }

    if let Some(cwd) = &options.cwd {
        if !cwd.exists() {
            return Err(anyhow!("Directory does not exist: {}", cwd.display()));
        }
        std::env::set_current_dir(cwd)?;
    }

    let mut workspace = WorkspaceBoundary::new(std::env::current_dir()?)
        .map_err(|error| anyhow!(error.to_string()))?;
    workspace.set_isolated_runtime(isolated);

    let mut config = if let Some(path) = placement.as_ref().and_then(|p| p.config_path.as_ref()) {
        load_config_from_file(path)
    } else if placement
        .as_ref()
        .map(|p| p.suppress_ambient_context)
        .unwrap_or(false)
    {
        load_config_without_files()
    } else if acp.is_some() {
        crate::config::loader::load_acp_config()?
    } else {
        load_config(None)
    };
    if let Some(router) = options.router {
        config.provider = router;
    }
    if let Some(policy) = &capabilities {
        config.max_iterations = policy.max_iterations.or(config.max_iterations);
        if let Some(hooks) = policy.hooks {
            config.hooks = Some(crate::hooks::loader::merge_hooks_with_ipc(
                config.hooks.take().unwrap_or_default(),
                crate::hooks::loader::resolve_hooks(hooks),
            ));
        }
    }

    let mut permission_layers = config.permissions_layers.clone().unwrap_or_default();
    if let Some(overrides) = &options.permission_overrides {
        permission_layers.push(PermissionsLayer {
            allow: overrides.allow.clone().unwrap_or_default(),
            deny: overrides.deny.clone().unwrap_or_default(),
            ask: overrides.ask.clone().unwrap_or_default(),
        });
    }
    if let Some(launch) = acp {
        if launch.sandbox {
            config.sandbox_profile = SandboxProfile::Strict;
            // The host owns the grant list on sandboxed launches. A project
            // config cannot extend it or execute commands via ambient hooks.
            config.workspace_additional_roots = None;
        }
        for root in &launch.add_dir {
            workspace
                .add_project_root(root)
                .map_err(|e| anyhow!("{e}"))?;
        }
        config.approval_mode.get_or_insert(ApprovalMode::Suggest);
    }
    if !permission_layers.is_empty() {
        config.permissions_layers = Some(permission_layers.clone());
    }
    let mut checker = PermissionChecker::new(
        config
            .approval_mode
            .unwrap_or(crate::config::loader::ApprovalMode::Suggest),
        Some(&permission_layers),
        std::env::current_dir().ok(),
    );
    checker.require_client_approval = acp.is_some_and(|launch| !launch.skip_permissions);
    if let Some(error) = checker.validation_error() {
        return Err(anyhow!("{error}"));
    }
    if options.headless_environment_credentials_only {
        let environment_key = match config.provider {
            crate::config::loader::ProviderKind::OpenRouter => {
                std::env::var("OPENROUTER_API_KEY").ok()
            }
            crate::config::loader::ProviderKind::Straitly => std::env::var("STRAITLY_API_KEY").ok(),
        };
        config.api_key = environment_key.filter(|value| !value.is_empty());
        match config.provider {
            crate::config::loader::ProviderKind::OpenRouter => config.openrouter_credential = None,
            crate::config::loader::ProviderKind::Straitly => config.straitly_credential = None,
        }
    }
    if let Some(reference) = &options.headless_credential_reference {
        // Explicit headless Keychain use is deliberately strict: unlike the
        // interactive fallback chain, report the safe resolver error instead
        // of silently trying an ambient credential source.
        config.api_key = Some(crate::credentials::resolve_credential(reference)?);
        match config.provider {
            crate::config::loader::ProviderKind::OpenRouter => config.openrouter_credential = None,
            crate::config::loader::ProviderKind::Straitly => config.straitly_credential = None,
        }
    }
    if let Some(path) = config
        .sandbox_deny_paths
        .iter()
        .find(|path| !std::path::Path::new(path).is_absolute())
    {
        return Err(anyhow!(
            "sandbox.deny_paths entries must be absolute paths: {path:?}"
        ));
    }
    for root in config.workspace_additional_roots.iter().flatten() {
        workspace
            .add_project_root(root)
            .map_err(|error| anyhow!("invalid workspace additional root {root:?}: {error}"))?;
    }
    let workspace = Arc::new(RwLock::new(workspace));
    let mode = options.mode.unwrap_or(Mode::Interactive);
    // Isolated placement is a capability ceiling, including when ambient config
    // was explicitly inherited. Tool allow rules cannot reopen its network.
    let sandbox_profile = if isolated {
        SandboxProfile::Strict
    } else {
        config.sandbox_profile
    };
    config.sandbox_profile = sandbox_profile;
    let mut features = get_features(mode, config.features.as_ref());
    if acp.is_some_and(|launch| launch.sandbox) {
        features.hooks = false;
    }
    if isolated {
        // These components still use global path helpers. Do not let an isolated
        // headless run silently create files under the caller's normal Heddle root.
        features.file_history = false;
        features.hooks = false;
        features.tasks = false;
    }
    let discovery = if placement
        .as_ref()
        .map(|p| p.suppress_ambient_context)
        .unwrap_or(false)
    {
        DiscoveryResult::default()
    } else {
        resolve_discovery(None, None)
    };

    let credential = match config.provider {
        crate::config::loader::ProviderKind::OpenRouter => &config.openrouter_credential,
        crate::config::loader::ProviderKind::Straitly => &config.straitly_credential,
    };
    if config.api_key.is_none() && credential.is_none() {
        return Err(anyhow!(
            "a router credential is required: configure the selected router's Keychain item, environment variable, or legacy api_key"
        ));
    }
    if let Some(model) = &options.model {
        config.model = model.clone();
    }
    if let Some(app_attribution) = &options.app_attribution {
        config.app_attribution = Some(app_attribution.clone());
    }

    let agent_definitions = load_agent_definitions(&discovery);
    let mut agent_def: Option<AgentDefinition> = None;
    if let Some(name) = &options.agent {
        let selected = agent_definitions.get(name).ok_or_else(|| {
            let avail = agent_definitions
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if avail.is_empty() {
                anyhow!("Agent not found: {name:?}. No agent definitions found.")
            } else {
                anyhow!("Agent not found: {name:?}. Available: {avail}")
            }
        })?;
        let def = if acp.is_some() {
            let def = crate::agents::loader::read_acp_persona(&selected.source)?;
            anyhow::ensure!(def.name == *name, "selected ACP persona name changed");
            def
        } else {
            selected.clone()
        };
        if let Some(m) = &def.model {
            config.model = m.clone();
        }
        agent_def = Some(def);
    }

    let base_system_prompt: String = agent_def
        .as_ref()
        .map(|d| d.system_prompt.clone())
        .or_else(|| options.system_prompt.clone())
        .or_else(|| config.system_prompt.clone())
        .unwrap_or_else(|| DEFAULT_PROMPT.to_string());

    let providers = create_providers(ProviderSettings::from(&config))?;
    let provider = providers.main.clone();
    let child_provider = Arc::new(RwLock::new(provider.clone()));

    // Tool registry
    let runtimes = config
        .sandbox_runtimes
        .as_ref()
        .map_err(|error| anyhow!("{error}"))?;
    let mut registry = ToolRegistry::new();
    let filter = capabilities
        .as_ref()
        .map(|policy| policy.tools)
        .or(options.tools.as_deref())
        .or(config.tools.as_deref());
    for tool in default_tools(
        &config.sandbox_deny_paths,
        config.web_fetch_allow_private_addresses,
        workspace.clone(),
        sandbox_profile,
        runtimes,
    ) {
        if filter.is_none_or(|names| names.iter().any(|name| name == tool.name())) {
            registry.register(tool)?;
        }
    }
    if !isolated {
        registry.register(crate::tools::save_memory::memory_tool_with_dirs(
            get_project_memory_dir(None),
            get_global_memory_dir(),
        ))?;
    }

    let (session_id, session_file, messages) = if let Some(target) = &options.resume {
        if acp.is_some() {
            let id = Uuid::parse_str(target)?;
            anyhow::ensure!(id.to_string() == *target, "expected canonical session ID");
            let found = get_project_sessions_dir(None).join(format!("{id}.jsonl"));
            let file = found.clone();
            let expected = target.clone();
            let cwd = std::env::current_dir()?;
            let (meta, loaded) = tokio::task::spawn_blocking(move || {
                crate::session::jsonl::acp_history(&file, &expected, &cwd, true)
            })
            .await??;
            if let Some(role) = meta.extra.get("acp_agent") {
                anyhow::ensure!(
                    role.as_str().is_some() && role.as_str() == options.agent.as_deref(),
                    "resume this session with its original --agent"
                );
            }
            (target.clone(), found, loaded)
        } else {
            let found = find_session(Some(target), None)
                .ok_or_else(|| anyhow!("Session not found: {target}"))?;
            let loaded = load_session(&found);
            let meta = crate::session::jsonl::load_session_meta(&found)
                .ok_or_else(|| anyhow!("invalid session header"))?;
            restore_interactive_workspace_roots(&workspace, &meta)?;
            (meta.id, found, loaded)
        }
    } else if let Some(target) = &options.fork {
        let source = find_session(Some(target), None)
            .ok_or_else(|| anyhow!("Session not found: {target}"))?;
        let source_meta = crate::session::jsonl::load_session_meta(&source)
            .ok_or_else(|| anyhow!("session metadata is missing: {}", source.display()))?;
        restore_interactive_workspace_roots(&workspace, &source_meta)?;
        let result = fork_session(&source, ForkOptions::default())?;
        let loaded = load_session(&result.session_file);
        (result.session_id, result.session_file, loaded)
    } else {
        let sid = Uuid::new_v4().to_string();
        let session_file =
            if let Some(path) = placement.as_ref().and_then(|p| p.transcript_path.clone()) {
                path
            } else if let Some(root) = placement.as_ref().and_then(|p| p.state_root.as_ref()) {
                root.join("sessions").join(format!("{sid}.jsonl"))
            } else {
                get_project_sessions_dir(None).join(format!("{sid}.jsonl"))
            };
        let mut meta = SessionMeta {
            kind: "session_meta".into(),
            id: sid.clone(),
            cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
            model: config.model.clone(),
            created: Utc::now().to_rfc3339(),
            heddle_version: "0.1.0".into(),
            name: options.session_name.clone(),
            forked_from: None,
            extra: std::iter::once((
                "workspace_roots".to_string(),
                workspace_roots_json(&workspace),
            ))
            .collect(),
        };
        if acp.is_some() {
            if let Some(name) = &options.agent {
                meta.extra
                    .insert("acp_agent".into(), serde_json::json!(name));
            }
        }
        write_session_meta(&session_file, &meta)?;

        let system_msg = build_system_message(
            &features,
            &sid,
            &base_system_prompt,
            !placement
                .as_ref()
                .map(|p| p.suppress_ambient_context)
                .unwrap_or(false),
            sandbox_profile,
        )?;
        append_message(&session_file, &system_msg)?;
        (sid, session_file, vec![system_msg])
    };

    append_context_marker(
        &session_file,
        &serde_json::json!({
            "type": "workspace_scope_resolved",
            "roots": workspace_roots_json(&workspace),
        }),
    )?;

    let cost_tracker = Arc::new(Mutex::new(CostTracker::new()));
    append_context_marker(
        &session_file,
        &serde_json::json!({
            "type": "capability_policy_resolved",
            "sandbox_profile": sandbox_profile.as_str(),
            "developer_runtimes": runtimes,
            "agent_network": if sandbox_profile == SandboxProfile::Strict { "deny" } else { "allow" },
            "provider_network": "separate",
            "hooks_enabled": features.hooks,
            "hook_environment": "minimal",
        }),
    )?;
    let mut model_pricing =
        ModelPricing::new(providers.api_key.clone(), config.base_url.as_deref());
    if !isolated
        && mode == Mode::Interactive
        && config.provider == ProviderKind::OpenRouter
        && config
            .base_url
            .as_deref()
            .is_none_or(|url| url.trim_end_matches('/') == OPENROUTER_API_URL)
    {
        model_pricing =
            model_pricing.with_cache(get_heddle_home().join("cache/openrouter-models-v1.json"));
    }

    let permission_checker = if config.approval_mode.is_some() || !permission_layers.is_empty() {
        Some(Arc::new(Mutex::new(checker)))
    } else {
        None
    };

    let hooks_runner = if features.hooks
        && config
            .hooks
            .as_ref()
            .map(|h| !h.is_empty())
            .unwrap_or(false)
    {
        Some(Arc::new(HooksRunner::new(
            config.hooks.clone().unwrap_or_default(),
            hook_mode_for(mode),
            session_id.clone(),
            std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            config.model.clone(),
        )))
    } else {
        None
    };

    let default_child_registry = registry.clone();
    if features.tasks {
        for tool in crate::tools::task_tools::task_tools(
            &session_id,
            crate::tasks::storage::get_tasks_path(None),
        ) {
            registry.register(tool)?;
        }
    }
    if !isolated {
        registry.register(crate::tools::save_plan::plan_tool_with_dir(
            session_id.clone(),
            Some(config.model.clone()),
            crate::plans::storage::get_plans_dir(None),
        ))?;
    }
    let mut child_registry = if let Some(policy) = &capabilities {
        if policy.tools.iter().any(|name| name == "ask_user") {
            registry.register(crate::tools::create_ask_user_tool(Arc::new(|_, _| {
                Box::pin(async { "User interaction not available in headless mode".to_string() })
            })))?;
        }
        registry = registry.subset(policy.tools);
        registry.clone()
    } else {
        default_child_registry
    };
    let acp_tools = acp.and(config.tools.as_deref());
    if let Some(names) = acp_tools {
        registry = registry.subset(names);
        child_registry = child_registry.subset(names);
    }
    let role_tools = acp
        .and(agent_def.as_ref())
        .and_then(|agent| agent.tools.as_deref());
    if let Some(names) = role_tools {
        registry = registry.subset(names);
        child_registry = child_registry.subset(names);
    }
    if capabilities
        .as_ref()
        .is_none_or(|p| p.tools.iter().any(|name| name == "subagent"))
        && acp_tools.is_none_or(|names| names.iter().any(|name| name == "subagent"))
        && role_tools.is_none_or(|names| names.iter().any(|name| name == "subagent"))
    {
        registry.register(create_subagent_tool_with_provider(
            child_provider.clone(),
            child_registry,
            SubagentOptions {
                permission_checker: permission_checker.clone(),
                cost_tracker: Some(cost_tracker.clone()),
                hooks_runner: hooks_runner.clone(),
                max_iterations: config.max_iterations,
                transcript_dir: Some(
                    session_file
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new("."))
                        .join("subagents")
                        .join(&session_id),
                ),
                parent_session_id: Some(session_id.clone()),
                plan_mode: matches!(config.approval_mode, Some(ApprovalMode::Plan)),
                ..SubagentOptions::default()
            },
        ))?;
    }
    let metrics_collector = if features.usage_data {
        Some(Arc::new(Mutex::new(MetricsCollector::new())))
    } else {
        None
    };
    let paste_cache = if features.paste_cache {
        Some(Arc::new(Mutex::new(PasteCache::default())))
    } else {
        None
    };

    let provider_call_status = if options.resume.is_some() || options.fork.is_some() {
        load_provider_call_status(&session_file)?
    } else {
        ProviderCallStatus::default()
    };
    Ok(SessionContext {
        config,
        sandbox_profile,
        provider,
        provider_key: providers.api_key,
        child_provider,
        weak_provider: providers.weak,
        editor_provider: providers.editor,
        registry,
        prompt_prefix: Arc::new(PromptPrefixTracker::default()),
        provider_call_status,
        messages,
        session_file,
        session_id,
        cost_tracker,
        model_pricing,
        permission_checker,
        hooks_runner,
        features,
        discovery: Some(discovery),
        agent_definitions,
        metrics_collector,
        paste_cache,
        session_start_time: Utc::now(),
        base_system_prompt,
        runtime_placement: placement,
        workspace_boundary: workspace,
    })
}

fn workspace_roots_json(workspace: &SharedWorkspaceBoundary) -> serde_json::Value {
    serde_json::json!(workspace
        .read()
        .roots_with_sources()
        .map(|root| serde_json::json!({
            "path": root.path(),
            "source": root.source().label(),
        }))
        .collect::<Vec<_>>())
}

fn restore_interactive_workspace_roots(
    workspace: &SharedWorkspaceBoundary,
    meta: &SessionMeta,
) -> Result<()> {
    let Some(roots) = meta
        .extra
        .get("workspace_roots")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(());
    };
    for root in roots {
        if root.get("source").and_then(serde_json::Value::as_str) != Some("session") {
            continue;
        }
        let path = root
            .get("path")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow!("invalid session workspace root provenance"))?;
        workspace
            .write()
            .add_interactive_root(path)
            .map_err(|error| {
                anyhow!("could not restore session workspace root {path:?}: {error}")
            })?;
    }
    Ok(())
}

fn hook_mode_for(mode: Mode) -> HookMode {
    match mode {
        Mode::Interactive | Mode::NonInteractive => HookMode::Interactive,
        Mode::Headless => HookMode::Headless,
    }
}
