//! Layered TOML config loader (defaults → global → local → env).
//!

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use toml::Value as TomlValue;

use crate::config::features::FeatureFlagsOverride;
use crate::config::paths::{get_heddle_home, get_local_heddle_dir};
use crate::credentials::{DEFAULT_OPENROUTER_CREDENTIAL, DEFAULT_STRAITLY_CREDENTIAL};
use crate::debug::debug;
use crate::hooks::loader::load_hooks;
use crate::hooks::types::ResolvedHooksConfig;
use crate::provider::settings::ProviderSettings;
pub use crate::provider::settings::{OpenRouterRoutingMode, ProviderKind};
use crate::provider::types::AppAttribution;
use crate::sandbox::{DeveloperRuntime, SandboxProfile};

fn apply_stream_timeouts_from_env(config: &mut HeddleConfig) {
    if let Ok(value) = std::env::var("HEDDLE_STREAM_IDLE_TIMEOUT_SECS") {
        if let Ok(seconds) = value.parse::<u64>() {
            config.stream_idle_timeout_secs = Some(seconds);
        }
    }
    if let Ok(value) = std::env::var("HEDDLE_STREAM_PROGRESS_TIMEOUT_SECS") {
        if let Ok(seconds) = value.parse::<u64>() {
            config.stream_progress_timeout_secs = Some(seconds);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    Suggest,
    AutoEdit,
    FullAuto,
    Plan,
    Yolo,
}

impl std::str::FromStr for ApprovalMode {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "suggest" => Ok(Self::Suggest),
            "auto-edit" => Ok(Self::AutoEdit),
            "full-auto" => Ok(Self::FullAuto),
            "plan" => Ok(Self::Plan),
            "yolo" => Ok(Self::Yolo),
            _ => Err(()),
        }
    }
}

impl ApprovalMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Suggest => "suggest",
            Self::AutoEdit => "auto-edit",
            Self::FullAuto => "full-auto",
            Self::Plan => "plan",
            Self::Yolo => "yolo",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PermissionsLayer {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub ask: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct HeddleConfig {
    /// Legacy plaintext API key from config or the `OPENROUTER_API_KEY` override.
    pub api_key: Option<String>,
    /// Non-secret provider credential reference, resolved only when building providers.
    /// Defaults to the standard macOS Keychain item and may be overridden in TOML.
    pub openrouter_credential: Option<String>,
    /// Non-secret Straitly credential reference, resolved only for Straitly.
    pub straitly_credential: Option<String>,
    /// Selects the provider used for agent sessions. Defaults to OpenRouter.
    pub provider: ProviderKind,

    pub model: String,
    pub weak_model: Option<String>,
    pub editor_model: Option<String>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub base_url: Option<String>,
    pub app_attribution: Option<AppAttribution>,
    pub openrouter_routing: OpenRouterRoutingMode,
    /// Maximum time a provider stream may go without receiving response bytes.
    pub stream_idle_timeout_secs: Option<u64>,
    /// Maximum seconds without meaningful model progress, independent of bytes.
    pub stream_progress_timeout_secs: Option<u64>,
    /// Upstream provider slugs excluded from every OpenRouter request.
    pub openrouter_provider_ignore: Vec<String>,
    /// Additional OpenRouter provider exclusions, keyed by model id.
    pub openrouter_model_provider_ignore: BTreeMap<String, Vec<String>>,

    pub system_prompt: Option<String>,
    pub approval_mode: Option<ApprovalMode>,
    pub instructions: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    /// Maximum model/tool-use rounds per agent turn. Defaults to the agent-loop limit.
    pub max_iterations: Option<u32>,
    pub parallel_tool_calls: Option<usize>,
    pub doom_loop_threshold: Option<u32>,
    pub budget_limit: Option<f64>,
    pub compact_trigger: Option<f64>,
    pub prune_protect: Option<u64>,
    pub prune_minimum: Option<u32>,
    pub compact_buffer: Option<f64>,
    pub web_fetch_allow_private_addresses: bool,
    pub features: Option<FeatureFlagsOverride>,

    pub permissions_layers: Option<Vec<PermissionsLayer>>,
    pub hooks: Option<ResolvedHooksConfig>,
    /// Project-local workspace expansions. Global configuration is deliberately ignored.
    pub workspace_additional_roots: Option<Vec<String>>,
    /// Absolute paths that receive extra read/write deny rules in the Bash sandbox.
    pub sandbox_deny_paths: Vec<String>,
    /// Named policy for Bash sessions. Evals intentionally override this to
    /// strict; headless sessions retain the configured profile.
    pub sandbox_profile: SandboxProfile,
    pub sandbox_runtimes: Result<Vec<DeveloperRuntime>, String>,
}

impl From<&HeddleConfig> for ProviderSettings {
    fn from(config: &HeddleConfig) -> Self {
        Self {
            api_key: config.api_key.clone(),
            openrouter_credential: config.openrouter_credential.clone(),
            straitly_credential: config.straitly_credential.clone(),
            provider: config.provider,
            model: config.model.clone(),
            weak_model: config.weak_model.clone(),
            editor_model: config.editor_model.clone(),
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            base_url: config.base_url.clone(),
            app_attribution: config.app_attribution.clone(),
            openrouter_routing: config.openrouter_routing,
            stream_idle_timeout_secs: config.stream_idle_timeout_secs,
            stream_progress_timeout_secs: config.stream_progress_timeout_secs,
            openrouter_provider_ignore: config.openrouter_provider_ignore.clone(),
            openrouter_model_provider_ignore: config.openrouter_model_provider_ignore.clone(),
        }
    }
}

impl Default for HeddleConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            openrouter_credential: Some(DEFAULT_OPENROUTER_CREDENTIAL.to_string()),
            straitly_credential: Some(DEFAULT_STRAITLY_CREDENTIAL.to_string()),
            provider: ProviderKind::OpenRouter,
            model: "openrouter/free".to_string(),
            weak_model: None,
            editor_model: None,
            max_tokens: None,
            temperature: None,
            base_url: None,
            app_attribution: None,
            openrouter_routing: OpenRouterRoutingMode::Balanced,
            stream_idle_timeout_secs: None,
            stream_progress_timeout_secs: None,
            openrouter_provider_ignore: Vec::new(),
            openrouter_model_provider_ignore: BTreeMap::new(),
            system_prompt: None,
            approval_mode: None,
            instructions: None,
            tools: None,
            max_iterations: None,
            parallel_tool_calls: None,
            doom_loop_threshold: None,
            budget_limit: None,
            compact_trigger: None,
            prune_protect: None,
            prune_minimum: None,
            compact_buffer: None,
            web_fetch_allow_private_addresses: false,
            features: None,
            permissions_layers: None,
            hooks: None,
            workspace_additional_roots: None,
            sandbox_deny_paths: Vec::new(),
            sandbox_profile: SandboxProfile::Developer,
            sandbox_runtimes: Ok(DeveloperRuntime::DEFAULT.to_vec()),
        }
    }
}

fn load_toml(path: &Path) -> TomlValue {
    if !path.exists() {
        return TomlValue::Table(Default::default());
    }
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return TomlValue::Table(Default::default()),
    };
    if content.trim().is_empty() {
        return TomlValue::Table(Default::default());
    }
    content
        .parse::<TomlValue>()
        .unwrap_or_else(|_| TomlValue::Table(Default::default()))
}

fn as_str(v: &TomlValue) -> Option<&str> {
    v.as_str()
}

fn as_int(v: &TomlValue) -> Option<i64> {
    v.as_integer()
}

fn as_float(v: &TomlValue) -> Option<f64> {
    v.as_float().or_else(|| v.as_integer().map(|i| i as f64))
}

fn as_bool(v: &TomlValue) -> Option<bool> {
    v.as_bool()
}

fn as_string_array(v: &TomlValue) -> Option<Vec<String>> {
    let arr = v.as_array()?;
    let filtered: Vec<String> = arr
        .iter()
        .filter_map(|x| x.as_str().map(|s| s.to_string()))
        .collect();
    if filtered.is_empty() {
        None
    } else {
        Some(filtered)
    }
}

fn apply_raw(config: &mut HeddleConfig, raw: &TomlValue) {
    let table = match raw.as_table() {
        Some(t) => t,
        None => return,
    };

    if let Some(s) = table.get("model").and_then(as_str) {
        config.model = s.to_string();
    }
    if let Some(s) = table.get("api_key").and_then(as_str) {
        config.api_key = Some(s.to_string());
    }
    // `routers` is the public term: OpenRouter and Straitly route a request
    // to a model/upstream. Keep `providers` as a migration alias for existing
    // configurations.
    let routers = table
        .get("routers")
        .or_else(|| table.get("providers"))
        .and_then(|value| value.as_table());
    if let Some(provider) = routers
        .and_then(|routers| routers.get("active"))
        .and_then(as_str)
        .and_then(|value| value.parse::<ProviderKind>().ok())
    {
        config.provider = provider;
    }
    let openrouter = routers
        .and_then(|routers| routers.get("openrouter"))
        .and_then(|value| value.as_table());
    if let Some(s) = openrouter
        .and_then(|openrouter| openrouter.get("credential"))
        .and_then(as_str)
    {
        config.openrouter_credential = Some(s.to_string());
    }
    if let Some(ignore) = openrouter
        .and_then(|openrouter| openrouter.get("ignore_providers"))
        .and_then(as_string_array)
    {
        config.openrouter_provider_ignore = ignore;
    }
    if let Some(models) = openrouter
        .and_then(|openrouter| openrouter.get("models"))
        .and_then(|value| value.as_table())
    {
        for (model, routing) in models {
            if let Some(ignore) = routing
                .as_table()
                .and_then(|routing| routing.get("ignore_providers"))
                .and_then(as_string_array)
            {
                config
                    .openrouter_model_provider_ignore
                    .insert(model.to_string(), ignore);
            }
        }
    }
    if let Some(s) = routers
        .and_then(|routers| routers.get("straitly"))
        .and_then(|value| value.as_table())
        .and_then(|straitly| straitly.get("credential"))
        .and_then(as_str)
    {
        config.straitly_credential = Some(s.to_string());
    }
    if let Some(s) = table.get("system_prompt").and_then(as_str) {
        config.system_prompt = Some(s.to_string());
    }
    if let Some(s) = table.get("weak_model").and_then(as_str) {
        config.weak_model = Some(s.to_string());
    }
    if let Some(s) = table.get("editor_model").and_then(as_str) {
        config.editor_model = Some(s.to_string());
    }
    if let Some(s) = table.get("base_url").and_then(as_str) {
        config.base_url = Some(s.to_string());
    }
    if let Some(mode) = table
        .get("openrouter_routing")
        .and_then(as_str)
        .and_then(|s| s.parse::<OpenRouterRoutingMode>().ok())
    {
        config.openrouter_routing = mode;
    }
    if let Some(t) = table.get("app_attribution").and_then(|v| v.as_table()) {
        let referer = t.get("referer").and_then(as_str).map(str::to_string);
        let title = t.get("title").and_then(as_str).map(str::to_string);
        if let (Some(referer), Some(title)) = (referer, title) {
            config.app_attribution = Some(AppAttribution {
                referer,
                title,
                categories: t.get("categories").and_then(as_str).map(str::to_string),
            });
        }
    }

    if let Some(n) = table.get("max_tokens").and_then(as_int) {
        config.max_tokens = Some(n as u64);
    }
    if let Some(n) = table.get("temperature").and_then(as_float) {
        config.temperature = Some(n);
    }
    if let Some(n) = table.get("stream_idle_timeout_secs").and_then(as_int) {
        config.stream_idle_timeout_secs = Some(n as u64);
    }
    if let Some(n) = table
        .get("stream_progress_timeout_secs")
        .and_then(as_int)
        .filter(|n| *n > 0)
    {
        config.stream_progress_timeout_secs = Some(n as u64);
    }
    if let Some(n) = table.get("max_iterations").and_then(as_int) {
        config.max_iterations = Some(n as u32);
    }
    if let Some(value) = table.get("parallel_tool_calls") {
        match as_int(value) {
            Some(n @ 1..=8) => config.parallel_tool_calls = Some(n as usize),
            _ => tracing::warn!("parallel_tool_calls must be an integer from 1 to 8"),
        }
    }
    if let Some(n) = table.get("doom_loop_threshold").and_then(as_int) {
        config.doom_loop_threshold = Some(n as u32);
    }
    if let Some(n) = table.get("budget_limit").and_then(as_float) {
        config.budget_limit = Some(n);
    }
    if let Some(n) = table.get("compact_trigger").and_then(as_float) {
        config.compact_trigger = Some(n);
    }
    if let Some(n) = table.get("prune_protect").and_then(as_int) {
        config.prune_protect = Some(n as u64);
    }
    if let Some(n) = table.get("prune_minimum").and_then(as_int) {
        config.prune_minimum = Some(n as u32);
    }
    if let Some(n) = table.get("compact_buffer").and_then(as_float) {
        config.compact_buffer = Some(n);
    }
    if let Some(b) = table
        .get("web_fetch_allow_private_addresses")
        .and_then(as_bool)
    {
        config.web_fetch_allow_private_addresses = b;
    }
    if let Some(profile) = table
        .get("sandbox")
        .and_then(|value| value.as_table())
        .and_then(|sandbox| sandbox.get("profile"))
        .and_then(as_str)
        .and_then(|value| value.parse::<SandboxProfile>().ok())
    {
        config.sandbox_profile = profile;
    }
    if let Some(value) = table
        .get("sandbox")
        .and_then(|sandbox| sandbox.get("runtimes"))
    {
        config.sandbox_runtimes = value
            .clone()
            .try_into::<Vec<DeveloperRuntime>>()
            .map_err(|_| "sandbox.runtimes must be an array of rust, python, node, or go".into());
    }

    if let Some(am) = table
        .get("approval_mode")
        .and_then(as_str)
        .and_then(|s| s.parse::<ApprovalMode>().ok())
    {
        config.approval_mode = Some(am);
    }

    if let Some(arr) = table.get("instructions").and_then(as_string_array) {
        config.instructions = Some(arr);
    }
    if let Some(arr) = table.get("tools").and_then(as_string_array) {
        config.tools = Some(arr);
    }

    if let Some(feat) = table.get("features").and_then(|v| v.as_table()) {
        let mut over = config.features.unwrap_or_default();
        if let Some(b) = feat.get("history").and_then(as_bool) {
            over.history = Some(b);
        }
        if let Some(b) = feat.get("usage_data").and_then(as_bool) {
            over.usage_data = Some(b);
        }
        if let Some(b) = feat.get("facets").and_then(as_bool) {
            over.facets = Some(b);
        }
        if let Some(b) = feat.get("file_history").and_then(as_bool) {
            over.file_history = Some(b);
        }
        if let Some(b) = feat.get("paste_cache").and_then(as_bool) {
            over.paste_cache = Some(b);
        }
        if let Some(b) = feat.get("status_line").and_then(as_bool) {
            over.status_line = Some(b);
        }
        if let Some(b) = feat.get("hooks").and_then(as_bool) {
            over.hooks = Some(b);
        }
        if let Some(b) = feat.get("tasks").and_then(as_bool) {
            over.tasks = Some(b);
        }
        if let Some(b) = feat.get("checkpoints").and_then(as_bool) {
            over.checkpoints = Some(b);
        }
        config.features = Some(over);
    }
}

fn extract_permissions(raw: &TomlValue) -> Option<PermissionsLayer> {
    let value = raw.as_table()?.get("permissions")?;
    // Preserve invalid types as invalid (empty) rule slots so checker validation
    // fails closed instead of silently removing a configured restriction.
    let Some(perms) = value.as_table() else {
        return Some(PermissionsLayer {
            allow: vec![],
            deny: vec![String::new()],
            ask: vec![],
        });
    };
    let to_strings = |key: &str| -> Vec<String> {
        match perms.get(key) {
            None => Vec::new(),
            Some(TomlValue::Array(values)) => values
                .iter()
                .map(|value| value.as_str().unwrap_or_default().to_string())
                .collect(),
            Some(_) => vec![String::new()],
        }
    };
    let allow = to_strings("allow");
    let deny = to_strings("deny");
    let ask = to_strings("ask");
    if allow.is_empty() && deny.is_empty() && ask.is_empty() {
        None
    } else {
        Some(PermissionsLayer { allow, deny, ask })
    }
}

fn extract_sandbox_deny_paths(raw: &TomlValue) -> Vec<String> {
    raw.as_table()
        .and_then(|table| table.get("sandbox"))
        .and_then(|sandbox| sandbox.as_table())
        .and_then(|sandbox| sandbox.get("deny_paths"))
        .and_then(as_string_array)
        .unwrap_or_default()
}

/// Load one explicitly selected configuration file without ambient global or
/// project discovery. Used by isolated headless sessions.
pub fn load_config_from_file(path: &Path) -> HeddleConfig {
    let raw = load_toml(path);
    let mut merged = HeddleConfig::default();
    apply_raw(&mut merged, &raw);
    if let Some(layer) = extract_permissions(&raw) {
        merged.permissions_layers = Some(vec![layer]);
    }
    let hooks = load_hooks(&TomlValue::Table(Default::default()), &raw);
    if !hooks.is_empty() {
        merged.hooks = Some(hooks);
    }
    merged.sandbox_deny_paths = extract_sandbox_deny_paths(&raw);
    // Headless workers commonly supply their provider credential through the
    // process environment, even when all policy is in the explicit file.
    if let Ok(api_key) = std::env::var("OPENROUTER_API_KEY") {
        if merged.provider == ProviderKind::OpenRouter {
            merged.api_key = Some(api_key);
            merged.openrouter_credential = None;
        }
    }
    if let Ok(api_key) = std::env::var("STRAITLY_API_KEY") {
        if merged.provider == ProviderKind::Straitly {
            merged.api_key = Some(api_key);
            merged.straitly_credential = None;
        }
    }
    merged
}

/// Load config from defaults → global → local → env vars.
pub fn load_config(local_dir: Option<&Path>) -> HeddleConfig {
    let global_path = get_heddle_home().join("config.toml");
    let local_root = local_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(get_local_heddle_dir);
    let local_path = local_root.join("config.toml");

    let layer = read_layer(&local_path)
        .unwrap_or_else(|_| (TomlValue::Table(Default::default()), String::new()));
    merge_config_layers(local_root, load_toml(&global_path), layer)
}

/// ACP hosts rely on configured permissions. A malformed or unreadable file
/// must not turn into a successful doctor report or a default session policy.
pub(crate) fn load_acp_config() -> anyhow::Result<HeddleConfig> {
    let local_root = get_local_heddle_dir();
    let (global, _) = read_layer(&get_heddle_home().join("config.toml"))?;
    let local = read_layer(&local_root.join("config.toml"))?;
    Ok(merge_config_layers(local_root, global, local))
}

fn read_layer(path: &Path) -> anyhow::Result<(TomlValue, String)> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((TomlValue::Table(Default::default()), String::new()));
        }
        Err(error) => return Err(anyhow::anyhow!("cannot read {}: {error}", path.display())),
    };
    // TOML diagnostics may quote a complete line containing credentials.
    let raw = text
        .parse::<TomlValue>()
        .map_err(|_| anyhow::anyhow!("invalid TOML in {}", path.display()))?;
    use sha2::{Digest, Sha384};
    Ok((raw, hex::encode(Sha384::digest(text.as_bytes()))))
}

fn merge_config_layers(
    local_root: std::path::PathBuf,
    global_raw: TomlValue,
    (mut local_raw, local_digest): (TomlValue, String),
) -> HeddleConfig {
    let mut merged = HeddleConfig::default();
    apply_raw(&mut merged, &global_raw);

    if let Some(local) = local_raw.as_table_mut() {
        // Only the operator may choose an authenticated endpoint or credential.
        for key in ["base_url", "api_key", "approval_mode"] {
            local.remove(key);
        }
        for alias in ["routers", "providers"] {
            if let Some(routers) = local.get_mut(alias).and_then(TomlValue::as_table_mut) {
                routers.remove("active");
                for provider in routers
                    .iter_mut()
                    .filter_map(|(_, value)| value.as_table_mut())
                {
                    provider.remove("credential");
                }
            }
        }
        let project = local_root.parent().and_then(|p| p.canonicalize().ok());
        let trusted = project
            .as_ref()
            .and_then(|path| path.to_str())
            .is_some_and(|path| {
                let grant = global_raw
                    .get("trusted_hook_workspaces")
                    .and_then(|v| v.get(path))
                    .and_then(TomlValue::as_str);
                grant == Some(local_digest.as_str())
            });
        local.remove("web_fetch_allow_private_addresses");
        if merged.sandbox_profile == SandboxProfile::Strict {
            if let Some(sandbox) = local.get_mut("sandbox").and_then(TomlValue::as_table_mut) {
                sandbox.remove("profile");
            }
        }
        if !trusted {
            local.remove("hooks");
        }
    }
    apply_raw(&mut merged, &local_raw);

    let mut layers: Vec<PermissionsLayer> = Vec::new();
    if let Some(l) = extract_permissions(&global_raw) {
        layers.push(l);
    }
    if let Some(l) = extract_permissions(&local_raw) {
        layers.push(l);
    }
    if !layers.is_empty() {
        merged.permissions_layers = Some(layers);
    }

    let hooks = load_hooks(&global_raw, &local_raw);
    if !hooks.is_empty() {
        merged.hooks = Some(hooks);
    }
    merged.sandbox_deny_paths = extract_sandbox_deny_paths(&global_raw);
    merged
        .sandbox_deny_paths
        .extend(extract_sandbox_deny_paths(&local_raw));
    merged.workspace_additional_roots = local_raw
        .as_table()
        .and_then(|table| table.get("workspace"))
        .and_then(|workspace| workspace.as_table())
        .and_then(|workspace| workspace.get("additional_roots"))
        .and_then(as_string_array)
        .map(|roots| {
            let project_root = local_root.parent().unwrap_or(&local_root);
            roots
                .into_iter()
                .map(|root| {
                    let path = Path::new(&root);
                    if path.is_absolute() {
                        root
                    } else {
                        project_root.join(path).to_string_lossy().into_owned()
                    }
                })
                .collect()
        });

    if let Ok(v) = std::env::var("HEDDLE_MODEL") {
        merged.model = v;
    }
    if let Ok(v) = std::env::var("OPENROUTER_API_KEY") {
        if merged.provider == ProviderKind::OpenRouter {
            merged.api_key = Some(v);
            merged.openrouter_credential = None;
        }
    }
    if let Ok(v) = std::env::var("STRAITLY_API_KEY") {
        if merged.provider == ProviderKind::Straitly {
            merged.api_key = Some(v);
            merged.straitly_credential = None;
        }
    }
    if let Ok(v) = std::env::var("HEDDLE_BASE_URL") {
        merged.base_url = Some(v);
    }
    if let Ok(v) = std::env::var("HEDDLE_OPENROUTER_ROUTING") {
        if let Ok(mode) = v.parse::<OpenRouterRoutingMode>() {
            merged.openrouter_routing = mode;
        }
    }
    if let (Ok(referer), Ok(title)) = (
        std::env::var("HEDDLE_APP_REFERER"),
        std::env::var("HEDDLE_APP_TITLE"),
    ) {
        merged.app_attribution = Some(AppAttribution {
            referer,
            title,
            categories: std::env::var("HEDDLE_APP_CATEGORIES").ok(),
        });
    }
    if let Ok(v) = std::env::var("HEDDLE_MAX_TOKENS") {
        if let Ok(n) = v.parse::<u64>() {
            merged.max_tokens = Some(n);
        }
    }
    if let Ok(v) = std::env::var("HEDDLE_TEMPERATURE") {
        if let Ok(n) = v.parse::<f64>() {
            merged.temperature = Some(n);
        }
    }
    apply_stream_timeouts_from_env(&mut merged);
    if let Ok(v) = std::env::var("HEDDLE_WEAK_MODEL") {
        merged.weak_model = Some(v);
    }
    if let Ok(v) = std::env::var("HEDDLE_APPROVAL_MODE") {
        if let Ok(am) = v.parse::<ApprovalMode>() {
            merged.approval_mode = Some(am);
        }
    }
    if let Ok(v) = std::env::var("HEDDLE_TOOLS") {
        let parsed: Vec<String> = v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !parsed.is_empty() {
            merged.tools = Some(parsed);
        }
    }
    if let Ok(v) = std::env::var("HEDDLE_WEB_FETCH_ALLOW_PRIVATE_ADDRESSES") {
        merged.web_fetch_allow_private_addresses =
            matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }

    debug("config", "loaded (api_key REDACTED if present)");
    merged
}

/// Load defaults and environment overrides without reading ambient TOML files.
/// Used by isolated headless sessions, whose caller supplies all filesystem roots.
pub fn load_config_without_files() -> HeddleConfig {
    let mut merged = HeddleConfig::default();

    if let Ok(v) = std::env::var("HEDDLE_MODEL") {
        merged.model = v;
    }
    if let Ok(v) = std::env::var("OPENROUTER_API_KEY") {
        if merged.provider == ProviderKind::OpenRouter {
            merged.api_key = Some(v);
            merged.openrouter_credential = None;
        }
    }
    if let Ok(v) = std::env::var("STRAITLY_API_KEY") {
        if merged.provider == ProviderKind::Straitly {
            merged.api_key = Some(v);
            merged.straitly_credential = None;
        }
    }
    if let Ok(v) = std::env::var("HEDDLE_BASE_URL") {
        merged.base_url = Some(v);
    }
    if let Ok(v) = std::env::var("HEDDLE_OPENROUTER_ROUTING") {
        if let Ok(mode) = v.parse::<OpenRouterRoutingMode>() {
            merged.openrouter_routing = mode;
        }
    }
    if let (Ok(referer), Ok(title)) = (
        std::env::var("HEDDLE_APP_REFERER"),
        std::env::var("HEDDLE_APP_TITLE"),
    ) {
        merged.app_attribution = Some(AppAttribution {
            referer,
            title,
            categories: std::env::var("HEDDLE_APP_CATEGORIES").ok(),
        });
    }
    if let Ok(v) = std::env::var("HEDDLE_MAX_TOKENS") {
        if let Ok(n) = v.parse::<u64>() {
            merged.max_tokens = Some(n);
        }
    }
    if let Ok(v) = std::env::var("HEDDLE_TEMPERATURE") {
        if let Ok(n) = v.parse::<f64>() {
            merged.temperature = Some(n);
        }
    }
    apply_stream_timeouts_from_env(&mut merged);
    if let Ok(v) = std::env::var("HEDDLE_WEAK_MODEL") {
        merged.weak_model = Some(v);
    }
    if let Ok(v) = std::env::var("HEDDLE_APPROVAL_MODE") {
        if let Ok(mode) = v.parse::<ApprovalMode>() {
            merged.approval_mode = Some(mode);
        }
    }
    if let Ok(v) = std::env::var("HEDDLE_TOOLS") {
        let tools: Vec<String> = v.split(',').map(|s| s.trim().to_string()).collect();
        if !tools.is_empty() {
            merged.tools = Some(tools);
        }
    }
    if let Ok(v) = std::env::var("HEDDLE_WEB_FETCH_ALLOW_PRIVATE_ADDRESSES") {
        merged.web_fetch_allow_private_addresses = matches!(v.as_str(), "1" | "true" | "yes");
    }

    merged
}
