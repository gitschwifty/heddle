//! Wire-format (snake_case) config schemas.
//!
//! Used by both the TOML loader and the headless IPC `init` message. Kept as a
//! separate module so the loader can produce internal config from these and the
//! IPC layer can validate inbound payloads against the same shape.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::sandbox::{DeveloperRuntime, SandboxProfile};

use crate::hooks::types::HooksConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalModeWire {
    Suggest,
    AutoEdit,
    FullAuto,
    Plan,
    Yolo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ProviderConfigSchema {
    pub model: Option<String>,
    pub weak_model: Option<String>,
    pub editor_model: Option<String>,
    pub max_tokens: Option<f64>,
    pub temperature: Option<f64>,
    pub base_url: Option<String>,
    pub app_attribution: Option<AppAttributionSchema>,
    pub openrouter_routing: Option<OpenRouterRoutingModeWire>,
    /// Maximum time a provider stream may be idle before it is aborted.
    pub stream_idle_timeout_secs: Option<u64>,
    /// Maximum seconds without meaningful stream progress (default 600).
    pub stream_progress_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct OpenRouterCredentialsSchema {
    /// Override the default `keychain:heddle/openrouter` non-secret credential reference.
    pub credential: Option<String>,
    /// OpenRouter upstream provider slugs to exclude for every model.
    pub ignore_providers: Option<Vec<String>>,
    /// Per-model additions to `ignore_providers`, keyed by the normal model id.
    pub models: Option<BTreeMap<String, OpenRouterModelRoutingSchema>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct OpenRouterModelRoutingSchema {
    /// OpenRouter upstream provider slugs to exclude for this model.
    pub ignore_providers: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct StraitlyCredentialsSchema {
    /// Override the default `keychain:heddle/straitly` non-secret credential reference.
    pub credential: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RouterKindWire {
    OpenRouter,
    Straitly,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct RoutersConfigSchema {
    pub active: Option<RouterKindWire>,
    pub openrouter: Option<OpenRouterCredentialsSchema>,
    pub straitly: Option<StraitlyCredentialsSchema>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum OpenRouterRoutingModeWire {
    Balanced,
    Nitro,
    Exacto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct AppAttributionSchema {
    pub referer: Option<String>,
    pub title: Option<String>,
    pub categories: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SessionConfigSchema {
    pub system_prompt: Option<String>,
    pub approval_mode: Option<ApprovalModeWire>,
    pub instructions: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub max_iterations: Option<f64>,
    /// Maximum concurrent read-only tool calls (default 1).
    #[schemars(range(min = 1, max = 8))]
    pub parallel_tool_calls: Option<u32>,
    pub doom_loop_threshold: Option<f64>,
    pub budget_limit: Option<f64>,
    pub compact_trigger: Option<f64>,
    pub prune_protect: Option<f64>,
    pub prune_minimum: Option<f64>,
    pub compact_buffer: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct FeaturesSchema {
    pub checkpoints: Option<bool>,
    pub history: Option<bool>,
    pub usage_data: Option<bool>,
    pub facets: Option<bool>,
    pub file_history: Option<bool>,
    pub paste_cache: Option<bool>,
    pub status_line: Option<bool>,
    pub hooks: Option<bool>,
    pub tasks: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct PermissionsConfigSchema {
    pub allow: Option<Vec<String>>,
    pub deny: Option<Vec<String>>,
    pub ask: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceConfigSchema {
    pub additional_roots: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SandboxConfigSchema {
    /// Named Bash sandbox policy. Sessions default to `developer`; evals
    /// enforce `strict` regardless of this value.
    pub profile: Option<SandboxProfile>,
    /// Additional absolute host paths Bash must not read or write.
    pub deny_paths: Option<Vec<String>>,
    /// Curated developer runtime categories available to Bash.
    pub runtimes: Option<Vec<DeveloperRuntime>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct HeddleConfigSchema {
    /// Global operator grants mapping canonical workspace paths to reviewed local config SHA-384 digests.
    pub trusted_hook_workspaces: Option<BTreeMap<String, String>>,
    /// Maximum time a provider stream may be idle before it is aborted.
    pub stream_idle_timeout_secs: Option<u64>,
    /// Maximum seconds without meaningful stream progress (default 600).
    pub stream_progress_timeout_secs: Option<u64>,
    /// Legacy plaintext credential. Prefer the default Keychain item or an override.
    pub api_key: Option<String>,
    /// Request routers such as OpenRouter and Straitly.
    pub routers: Option<RoutersConfigSchema>,
    /// Deprecated compatibility alias for `routers`.
    pub providers: Option<RoutersConfigSchema>,
    pub model: Option<String>,
    pub weak_model: Option<String>,
    pub editor_model: Option<String>,
    pub max_tokens: Option<f64>,
    pub temperature: Option<f64>,
    pub base_url: Option<String>,
    pub app_attribution: Option<AppAttributionSchema>,
    pub openrouter_routing: Option<OpenRouterRoutingModeWire>,
    pub system_prompt: Option<String>,
    pub approval_mode: Option<ApprovalModeWire>,
    pub instructions: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub max_iterations: Option<f64>,
    /// Maximum concurrent read-only tool calls (default 1).
    #[schemars(range(min = 1, max = 8))]
    pub parallel_tool_calls: Option<u32>,
    pub doom_loop_threshold: Option<f64>,
    pub budget_limit: Option<f64>,
    pub compact_trigger: Option<f64>,
    pub prune_protect: Option<f64>,
    pub prune_minimum: Option<f64>,
    pub compact_buffer: Option<f64>,
    pub web_fetch_allow_private_addresses: Option<bool>,
    pub features: Option<FeaturesSchema>,
    pub permissions: Option<PermissionsConfigSchema>,
    pub hooks: Option<HooksConfig>,
    pub workspace: Option<WorkspaceConfigSchema>,
    pub sandbox: Option<SandboxConfigSchema>,
}
