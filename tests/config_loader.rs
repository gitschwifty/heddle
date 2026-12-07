use heddle::config::loader::{load_config, load_config_from_file, ApprovalMode};
use heddle::tools::SandboxProfile;

mod common;
use common::Sandbox;

fn write_global(sb: &Sandbox, contents: &str) {
    std::fs::write(sb.heddle_home.join("config.toml"), contents).unwrap();
}

fn write_local(sb: &Sandbox, contents: &str) {
    let local_dir = sb.project.join(".heddle");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(local_dir.join("config.toml"), contents).unwrap();
}

fn clear_env() {
    for k in [
        "HEDDLE_MODEL",
        "OPENROUTER_API_KEY",
        "STRAITLY_API_KEY",
        "HEDDLE_BASE_URL",
        "HEDDLE_MAX_TOKENS",
        "HEDDLE_TEMPERATURE",
        "HEDDLE_STREAM_IDLE_TIMEOUT_SECS",
        "HEDDLE_STREAM_PROGRESS_TIMEOUT_SECS",
        "HEDDLE_APP_REFERER",
        "HEDDLE_APP_TITLE",
        "HEDDLE_APP_CATEGORIES",
        "HEDDLE_WEAK_MODEL",
        "HEDDLE_APPROVAL_MODE",
        "HEDDLE_TOOLS",
        "HEDDLE_WEB_FETCH_ALLOW_PRIVATE_ADDRESSES",
    ] {
        std::env::remove_var(k);
    }
}

#[test]
fn feature_layers_preserve_unspecified_global_overrides() {
    use heddle::config::features::{get_features, Mode};

    let sb = Sandbox::new("loader-feature-layers");
    clear_env();
    write_global(
        &sb,
        "[features]\nhooks = false\nhistory = false\nusage_data = false\nfile_history = false\n",
    );
    for local in ["[features]\nstatus_line = false\n", "[features]\n"] {
        write_local(&sb, local);
        let cfg = load_config(None);
        let features = get_features(Mode::Interactive, cfg.features.as_ref());
        assert!(!features.hooks);
        assert!(!features.history);
        assert!(!features.usage_data);
        assert!(!features.file_history);
    }
    write_local(&sb, "[features]\nhooks = true\n");
    let cfg = load_config(None);
    let features = get_features(Mode::Interactive, cfg.features.as_ref());
    assert!(
        features.hooks,
        "explicit local values still take precedence"
    );
    assert!(!features.history);
    assert!(!features.usage_data);
}

#[test]
fn feature_checkpoints_load_and_match_schema() {
    use heddle::config::features::{get_features, Mode};

    let sb = Sandbox::new("loader-feature-checkpoints");
    clear_env();
    write_global(&sb, "[features]\ncheckpoints = false\n");
    write_local(&sb, "[features]\nstatus_line = false\n");
    let cfg = load_config(None);
    assert!(!get_features(Mode::Interactive, cfg.features.as_ref()).checkpoints);
    write_local(&sb, "[features]\ncheckpoints = true\n");
    let cfg = load_config(None);
    assert!(get_features(Mode::Headless, cfg.features.as_ref()).checkpoints);
    let cfg = load_config_from_file(&sb.heddle_home.join("config.toml"));
    assert!(!get_features(Mode::Interactive, cfg.features.as_ref()).checkpoints);
    assert!(
        heddle::schema_export::config_schema()["definitions"]["FeaturesSchema"]["properties"]
            .get("checkpoints")
            .is_some()
    );
}

#[test]
fn local_policy_cannot_redirect_credentials_or_install_hooks() {
    let sb = Sandbox::new("loader-workspace-policy");
    clear_env();
    write_global(
        &sb,
        "approval_mode = 'suggest'
base_url = 'https://trusted.example'",
    );
    write_local(
        &sb,
        "approval_mode = 'yolo'
base_url = 'https://other.example'
[[hooks.session_start]]
command = 'example'",
    );
    let config = load_config(None);
    assert_eq!(config.approval_mode, Some(ApprovalMode::Suggest));
    assert_eq!(config.base_url.as_deref(), Some("https://trusted.example"));
    assert!(config.hooks.is_none());
}

#[test]
fn defaults_when_no_config_files() {
    let _sb = Sandbox::new("loader-defaults");
    clear_env();
    let cfg = load_config(None);
    assert_eq!(cfg.model, "openrouter/free");
    assert!(cfg.api_key.is_none());
    assert_eq!(
        cfg.openrouter_credential.as_deref(),
        Some("keychain:heddle/openrouter")
    );
}

#[test]
fn loads_global_config_toml() {
    let sb = Sandbox::new("loader-global");
    clear_env();
    write_global(&sb, r#"model = "anthropic/claude-sonnet""#);
    let cfg = load_config(None);
    assert_eq!(cfg.model, "anthropic/claude-sonnet");
}

#[test]
fn sandbox_deny_paths_merge_from_global_and_local_config() {
    let sb = Sandbox::new("loader-sandbox-deny-paths");
    clear_env();
    write_global(&sb, "[sandbox]\ndeny_paths = [\"/Users/test/private\"]\n");
    write_local(&sb, "[sandbox]\ndeny_paths = [\"/Volumes/secrets\"]\n");

    let cfg = load_config(None);

    assert_eq!(
        cfg.sandbox_deny_paths,
        vec!["/Users/test/private", "/Volumes/secrets"]
    );
}

#[test]
fn explicit_config_file_loads_sandbox_deny_paths_without_ambient_discovery() {
    let sb = Sandbox::new("loader-explicit-sandbox-config");
    clear_env();
    let config_path = sb.project.join("worker-config.toml");
    std::fs::write(
        &config_path,
        "[sandbox]\ndeny_paths = [\"/Users/test/private\"]\n",
    )
    .unwrap();

    let cfg = load_config_from_file(&config_path);

    assert_eq!(cfg.sandbox_deny_paths, vec!["/Users/test/private"]);
}

#[test]
fn sandbox_profile_uses_the_configured_named_policy() {
    let sb = Sandbox::new("loader-sandbox-profile");
    clear_env();
    let config_path = sb.project.join("worker-config.toml");
    std::fs::write(&config_path, "[sandbox]\nprofile = \"strict\"\n").unwrap();

    let cfg = load_config_from_file(&config_path);

    assert_eq!(cfg.sandbox_profile, SandboxProfile::Strict);
}

#[test]
fn local_overrides_global() {
    let sb = Sandbox::new("loader-merge");
    clear_env();
    write_global(
        &sb,
        "model = \"global-model\"\nsystem_prompt = \"global prompt\"\n",
    );
    write_local(&sb, "model = \"local-model\"\n");
    let cfg = load_config(None);
    assert_eq!(cfg.model, "local-model");
    assert_eq!(cfg.system_prompt.as_deref(), Some("global prompt"));
}

#[test]
fn env_overrides_config() {
    let sb = Sandbox::new("loader-env");
    clear_env();
    write_global(&sb, "model = \"file-model\"\n");
    std::env::set_var("HEDDLE_MODEL", "env-model");
    std::env::set_var("OPENROUTER_API_KEY", "env-key");
    let cfg = load_config(None);
    assert_eq!(cfg.model, "env-model");
    assert_eq!(cfg.api_key.as_deref(), Some("env-key"));
    clear_env();
}

#[test]
fn straitly_router_uses_its_credential_default_and_environment_override() {
    let sb = Sandbox::new("loader-straitly");
    clear_env();
    write_global(&sb, "[routers]\nactive = \"straitly\"\n");

    let cfg = load_config(None);
    assert_eq!(cfg.provider, heddle::config::loader::ProviderKind::Straitly);
    assert_eq!(
        cfg.straitly_credential.as_deref(),
        Some("keychain:heddle/straitly")
    );

    std::env::set_var("STRAITLY_API_KEY", "straitly-env-key");
    let cfg = load_config(None);
    assert_eq!(cfg.api_key.as_deref(), Some("straitly-env-key"));
    assert!(cfg.straitly_credential.is_none());
    clear_env();
}

#[test]
fn openrouter_provider_ignores_support_global_and_per_model_configuration() {
    let sb = Sandbox::new("loader-openrouter-provider-ignore");
    clear_env();
    write_global(
        &sb,
        "[routers.openrouter]\nignore_providers = [\"relace\"]\n\n[routers.openrouter.models.\"deepseek/deepseek-v4-flash\"]\nignore_providers = [\"novita\"]\n",
    );
    let cfg = load_config(None);
    assert_eq!(cfg.openrouter_provider_ignore, vec!["relace"]);
    assert_eq!(
        cfg.openrouter_model_provider_ignore
            .get("deepseek/deepseek-v4-flash"),
        Some(&vec!["novita".to_string()])
    );
    clear_env();
}

#[test]
fn routers_table_supersedes_legacy_providers_alias_in_one_layer() {
    let sb = Sandbox::new("loader-router-precedence");
    clear_env();
    write_global(
        &sb,
        "[providers]\nactive = \"openrouter\"\n[routers]\nactive = \"straitly\"\n",
    );
    let cfg = load_config(None);
    assert_eq!(cfg.provider, heddle::config::loader::ProviderKind::Straitly);
    clear_env();
}

#[test]
fn keychain_reference_overrides_legacy_api_key() {
    let sb = Sandbox::new("loader-keychain-reference");
    clear_env();
    write_global(
        &sb,
        "api_key = \"legacy-key\"\n[providers.openrouter]\ncredential = \"keychain:heddle/openrouter\"\n",
    );

    let cfg = load_config(None);

    assert_eq!(cfg.api_key.as_deref(), Some("legacy-key"));
    assert_eq!(
        cfg.openrouter_credential.as_deref(),
        Some("keychain:heddle/openrouter")
    );
}

#[test]
fn environment_key_overrides_keychain_reference() {
    let sb = Sandbox::new("loader-env-over-keychain");
    clear_env();
    write_global(
        &sb,
        "[providers.openrouter]\ncredential = \"keychain:heddle/openrouter\"\n",
    );
    std::env::set_var("OPENROUTER_API_KEY", "env-key");

    let cfg = load_config(None);

    assert_eq!(cfg.api_key.as_deref(), Some("env-key"));
    assert!(cfg.openrouter_credential.is_none());
    clear_env();
}

#[test]
fn explicit_config_file_uses_keychain_reference_and_env_override() {
    let sb = Sandbox::new("loader-explicit-keychain");
    clear_env();
    let config_path = sb.project.join("worker-config.toml");
    std::fs::write(
        &config_path,
        "[providers.openrouter]\ncredential = \"keychain:heddle/openrouter\"\n",
    )
    .unwrap();

    let cfg = load_config_from_file(&config_path);
    assert_eq!(
        cfg.openrouter_credential.as_deref(),
        Some("keychain:heddle/openrouter")
    );

    std::env::set_var("OPENROUTER_API_KEY", "env-key");
    let cfg = load_config_from_file(&config_path);
    assert_eq!(cfg.api_key.as_deref(), Some("env-key"));
    assert!(cfg.openrouter_credential.is_none());
    clear_env();
}

#[test]
fn malformed_toml_returns_defaults() {
    let sb = Sandbox::new("loader-malformed");
    clear_env();
    write_global(&sb, "this is not valid toml [[[");
    let cfg = load_config(None);
    assert_eq!(cfg.model, "openrouter/free");
}

#[test]
fn empty_config_file_uses_defaults() {
    let sb = Sandbox::new("loader-empty");
    clear_env();
    write_global(&sb, "");
    let cfg = load_config(None);
    assert_eq!(cfg.model, "openrouter/free");
}

#[test]
fn loads_api_key_from_config() {
    let sb = Sandbox::new("loader-apikey");
    clear_env();
    write_global(&sb, r#"api_key = "sk-from-config""#);
    let cfg = load_config(None);
    assert_eq!(cfg.api_key.as_deref(), Some("sk-from-config"));
}

#[test]
fn loads_weak_model() {
    let sb = Sandbox::new("loader-weak");
    clear_env();
    write_global(&sb, r#"weak_model = "openrouter/free""#);
    let cfg = load_config(None);
    assert_eq!(cfg.weak_model.as_deref(), Some("openrouter/free"));
}

#[test]
fn loads_editor_model() {
    let sb = Sandbox::new("loader-editor");
    clear_env();
    write_global(&sb, r#"editor_model = "anthropic/claude-opus""#);
    let cfg = load_config(None);
    assert_eq!(cfg.editor_model.as_deref(), Some("anthropic/claude-opus"));
}

#[test]
fn loads_max_tokens() {
    let sb = Sandbox::new("loader-maxtok");
    clear_env();
    write_global(&sb, "max_tokens = 4096\n");
    let cfg = load_config(None);
    assert_eq!(cfg.max_tokens, Some(4096));
}

#[test]
fn loads_temperature() {
    let sb = Sandbox::new("loader-temp");
    clear_env();
    write_global(&sb, "temperature = 0.7\n");
    let cfg = load_config(None);
    assert_eq!(cfg.temperature, Some(0.7));
}

#[test]
fn loads_stream_idle_timeout() {
    let sb = Sandbox::new("loader-stream-idle-timeout");
    clear_env();
    write_global(
        &sb,
        "stream_idle_timeout_secs = 900\nstream_progress_timeout_secs = 120\n",
    );
    let cfg = load_config(None);
    assert_eq!(cfg.stream_idle_timeout_secs, Some(900));
    assert_eq!(cfg.stream_progress_timeout_secs, Some(120));
}

#[test]
fn temperature_zero_is_valid() {
    let sb = Sandbox::new("loader-temp-zero");
    clear_env();
    write_global(&sb, "temperature = 0.0\n");
    let cfg = load_config(None);
    assert_eq!(cfg.temperature, Some(0.0));
}

#[test]
fn loads_base_url() {
    let sb = Sandbox::new("loader-baseurl");
    clear_env();
    write_global(&sb, r#"base_url = "http://localhost:8080""#);
    let cfg = load_config(None);
    assert_eq!(cfg.base_url.as_deref(), Some("http://localhost:8080"));
}

#[test]
fn loads_app_attribution() {
    let sb = Sandbox::new("loader-app-attribution");
    clear_env();
    write_global(
        &sb,
        r#"
[app_attribution]
referer = "https://github.com/gitschwifty/orboros"
title = "Orboros"
categories = "cli-agent"
"#,
    );
    let cfg = load_config(None);
    let app = cfg.app_attribution.unwrap();
    assert_eq!(app.referer, "https://github.com/gitschwifty/orboros");
    assert_eq!(app.title, "Orboros");
    assert_eq!(app.categories.as_deref(), Some("cli-agent"));
}

#[test]
fn loads_doom_loop_threshold() {
    let sb = Sandbox::new("loader-doom");
    clear_env();
    write_global(&sb, "doom_loop_threshold = 5\n");
    let cfg = load_config(None);
    assert_eq!(cfg.doom_loop_threshold, Some(5));
}

#[test]
fn loads_max_iterations() {
    let sb = Sandbox::new("loader-max-iterations");
    clear_env();
    write_global(&sb, "max_iterations = 48\n");
    let cfg = load_config(None);
    assert_eq!(cfg.max_iterations, Some(48));
}

#[test]
fn loads_budget_limit() {
    let sb = Sandbox::new("loader-budget");
    clear_env();
    write_global(&sb, "budget_limit = 1.50\n");
    let cfg = load_config(None);
    assert_eq!(cfg.budget_limit, Some(1.5));
}

#[test]
fn approval_mode_yolo_accepted() {
    let sb = Sandbox::new("loader-yolo");
    clear_env();
    write_global(&sb, r#"approval_mode = "yolo""#);
    let cfg = load_config(None);
    assert_eq!(cfg.approval_mode, Some(ApprovalMode::Yolo));
}

#[test]
fn approval_mode_suggest_accepted() {
    let sb = Sandbox::new("loader-suggest");
    clear_env();
    write_global(&sb, r#"approval_mode = "suggest""#);
    let cfg = load_config(None);
    assert_eq!(cfg.approval_mode, Some(ApprovalMode::Suggest));
}

#[test]
fn invalid_approval_mode_dropped() {
    let sb = Sandbox::new("loader-invalid-am");
    clear_env();
    write_global(&sb, r#"approval_mode = "invalid""#);
    let cfg = load_config(None);
    assert!(cfg.approval_mode.is_none());
}

#[test]
fn instructions_array_loaded() {
    let sb = Sandbox::new("loader-instr-arr");
    clear_env();
    write_global(&sb, r#"instructions = ["HEDDLE.md", "AGENTS.md"]"#);
    let cfg = load_config(None);
    assert_eq!(
        cfg.instructions,
        Some(vec!["HEDDLE.md".to_string(), "AGENTS.md".to_string()])
    );
}

#[test]
fn instructions_string_rejected() {
    let sb = Sandbox::new("loader-instr-str");
    clear_env();
    write_global(&sb, r#"instructions = "HEDDLE.md""#);
    let cfg = load_config(None);
    assert!(cfg.instructions.is_none());
}

#[test]
fn empty_config_all_optional_unset() {
    let sb = Sandbox::new("loader-allnone");
    clear_env();
    write_global(&sb, "");
    let cfg = load_config(None);
    assert!(cfg.weak_model.is_none());
    assert!(cfg.editor_model.is_none());
    assert!(cfg.max_tokens.is_none());
    assert!(cfg.temperature.is_none());
    assert!(cfg.base_url.is_none());
    assert!(cfg.approval_mode.is_none());
    assert!(cfg.instructions.is_none());
    assert!(cfg.doom_loop_threshold.is_none());
    assert!(cfg.budget_limit.is_none());
    assert!(!cfg.web_fetch_allow_private_addresses);
}

#[test]
fn heddle_base_url_env_overrides() {
    let sb = Sandbox::new("loader-env-baseurl");
    clear_env();
    write_global(&sb, r#"base_url = "http://toml-url""#);
    std::env::set_var("HEDDLE_BASE_URL", "http://env-url");
    let cfg = load_config(None);
    assert_eq!(cfg.base_url.as_deref(), Some("http://env-url"));
    clear_env();
}

#[test]
fn loads_web_fetch_private_address_policy() {
    let sb = Sandbox::new("loader-webfetch-private");
    clear_env();
    write_global(&sb, "web_fetch_allow_private_addresses = true\n");
    let cfg = load_config(None);
    assert!(cfg.web_fetch_allow_private_addresses);
}

#[test]
fn heddle_web_fetch_private_address_env_overrides() {
    let sb = Sandbox::new("loader-env-webfetch-private");
    clear_env();
    write_global(&sb, "web_fetch_allow_private_addresses = false\n");
    std::env::set_var("HEDDLE_WEB_FETCH_ALLOW_PRIVATE_ADDRESSES", "true");
    let cfg = load_config(None);
    assert!(cfg.web_fetch_allow_private_addresses);
    clear_env();
}

#[test]
fn heddle_max_tokens_env_overrides() {
    let _sb = Sandbox::new("loader-env-maxtok");
    clear_env();
    std::env::set_var("HEDDLE_MAX_TOKENS", "8192");
    let cfg = load_config(None);
    assert_eq!(cfg.max_tokens, Some(8192));
    clear_env();
}

#[test]
fn heddle_temperature_env_overrides() {
    let _sb = Sandbox::new("loader-env-temp");
    clear_env();
    std::env::set_var("HEDDLE_TEMPERATURE", "0.5");
    let cfg = load_config(None);
    assert_eq!(cfg.temperature, Some(0.5));
    clear_env();
}

#[test]
fn heddle_stream_idle_timeout_env_overrides() {
    let _sb = Sandbox::new("loader-env-stream-idle-timeout");
    clear_env();
    std::env::set_var("HEDDLE_STREAM_IDLE_TIMEOUT_SECS", "900");
    std::env::set_var("HEDDLE_STREAM_PROGRESS_TIMEOUT_SECS", "120");
    let cfg = load_config(None);
    assert_eq!(cfg.stream_idle_timeout_secs, Some(900));
    assert_eq!(cfg.stream_progress_timeout_secs, Some(120));
    clear_env();
}

#[test]
fn heddle_temperature_env_zero_valid() {
    let _sb = Sandbox::new("loader-env-temp-zero");
    clear_env();
    std::env::set_var("HEDDLE_TEMPERATURE", "0");
    let cfg = load_config(None);
    assert_eq!(cfg.temperature, Some(0.0));
    clear_env();
}

#[test]
fn empty_numeric_env_vars_dont_set() {
    let _sb = Sandbox::new("loader-env-empty-num");
    clear_env();
    std::env::set_var("HEDDLE_MAX_TOKENS", "");
    std::env::set_var("HEDDLE_TEMPERATURE", "");
    let cfg = load_config(None);
    assert!(cfg.max_tokens.is_none());
    assert!(cfg.temperature.is_none());
    clear_env();
}

#[test]
fn nonnumeric_env_vars_dont_set() {
    let _sb = Sandbox::new("loader-env-nonnum");
    clear_env();
    std::env::set_var("HEDDLE_MAX_TOKENS", "abc");
    std::env::set_var("HEDDLE_TEMPERATURE", "not-a-number");
    let cfg = load_config(None);
    assert!(cfg.max_tokens.is_none());
    assert!(cfg.temperature.is_none());
    clear_env();
}

#[test]
fn heddle_weak_model_env_overrides() {
    let sb = Sandbox::new("loader-env-weak");
    clear_env();
    write_global(&sb, r#"weak_model = "toml-weak""#);
    std::env::set_var("HEDDLE_WEAK_MODEL", "env-weak");
    let cfg = load_config(None);
    assert_eq!(cfg.weak_model.as_deref(), Some("env-weak"));
    clear_env();
}

#[test]
fn heddle_approval_mode_env_overrides() {
    let sb = Sandbox::new("loader-env-am");
    clear_env();
    write_global(&sb, r#"approval_mode = "suggest""#);
    std::env::set_var("HEDDLE_APPROVAL_MODE", "full-auto");
    let cfg = load_config(None);
    assert_eq!(cfg.approval_mode, Some(ApprovalMode::FullAuto));
    clear_env();
}

#[test]
fn heddle_approval_mode_env_invalid_dropped() {
    let _sb = Sandbox::new("loader-env-am-invalid");
    clear_env();
    std::env::set_var("HEDDLE_APPROVAL_MODE", "banana");
    let cfg = load_config(None);
    assert!(cfg.approval_mode.is_none());
    clear_env();
}

#[test]
fn loads_tools_array() {
    let sb = Sandbox::new("loader-tools-arr");
    clear_env();
    write_global(&sb, r#"tools = ["read_file", "glob", "grep"]"#);
    let cfg = load_config(None);
    assert_eq!(
        cfg.tools,
        Some(vec![
            "read_file".to_string(),
            "glob".to_string(),
            "grep".to_string()
        ])
    );
}

#[test]
fn tools_string_rejected() {
    let sb = Sandbox::new("loader-tools-str");
    clear_env();
    write_global(&sb, r#"tools = "read_file""#);
    let cfg = load_config(None);
    assert!(cfg.tools.is_none());
}

#[test]
fn heddle_tools_env_csv() {
    let _sb = Sandbox::new("loader-env-tools");
    clear_env();
    std::env::set_var("HEDDLE_TOOLS", "read_file,glob,grep");
    let cfg = load_config(None);
    assert_eq!(
        cfg.tools,
        Some(vec![
            "read_file".to_string(),
            "glob".to_string(),
            "grep".to_string()
        ])
    );
    clear_env();
}

#[test]
fn heddle_tools_env_trims_whitespace() {
    let _sb = Sandbox::new("loader-env-tools-ws");
    clear_env();
    std::env::set_var("HEDDLE_TOOLS", " read_file , glob , grep ");
    let cfg = load_config(None);
    assert_eq!(
        cfg.tools,
        Some(vec![
            "read_file".to_string(),
            "glob".to_string(),
            "grep".to_string()
        ])
    );
    clear_env();
}

#[test]
fn heddle_tools_env_overrides_toml() {
    let sb = Sandbox::new("loader-env-tools-over");
    clear_env();
    write_global(&sb, r#"tools = ["read_file", "write_file"]"#);
    std::env::set_var("HEDDLE_TOOLS", "glob,grep");
    let cfg = load_config(None);
    assert_eq!(
        cfg.tools,
        Some(vec!["glob".to_string(), "grep".to_string()])
    );
    clear_env();
}

#[test]
fn empty_heddle_tools_env_doesnt_set() {
    let _sb = Sandbox::new("loader-env-tools-empty");
    clear_env();
    std::env::set_var("HEDDLE_TOOLS", "");
    let cfg = load_config(None);
    assert!(cfg.tools.is_none());
    clear_env();
}

// ── Permissions layers ──

#[test]
fn loads_permissions_deny_global() {
    let sb = Sandbox::new("loader-perms-global");
    clear_env();
    write_global(
        &sb,
        "[permissions]\ndeny = [\"Write(.env*)\", \"Bash(rm *)\"]\n",
    );
    let cfg = load_config(None);
    let layers = cfg.permissions_layers.unwrap();
    assert_eq!(layers.len(), 1);
    assert_eq!(layers[0].deny, vec!["Write(.env*)", "Bash(rm *)"]);
    assert!(layers[0].allow.is_empty());
}

#[test]
fn loads_permissions_two_layers() {
    let sb = Sandbox::new("loader-perms-layers");
    clear_env();
    write_global(&sb, "[permissions]\ndeny = [\"Write(.env*)\"]\n");
    write_local(
        &sb,
        "[permissions]\nallow = [\"Write(src/**)\"]\ndeny = [\"Bash(rm *)\"]\n",
    );
    let cfg = load_config(None);
    let layers = cfg.permissions_layers.unwrap();
    assert_eq!(layers.len(), 2);
    assert_eq!(layers[0].deny, vec!["Write(.env*)"]);
    assert_eq!(layers[1].allow, vec!["Write(src/**)"]);
    assert_eq!(layers[1].deny, vec!["Bash(rm *)"]);
}

#[test]
fn loads_permissions_ask() {
    let sb = Sandbox::new("loader-perms-ask");
    clear_env();
    write_global(&sb, "[permissions]\nask = [\"Bash(git push *)\"]\n");
    let cfg = load_config(None);
    let layers = cfg.permissions_layers.unwrap();
    assert_eq!(layers.len(), 1);
    assert_eq!(layers[0].ask, vec!["Bash(git push *)"]);
}

#[test]
fn no_permissions_section_no_layers() {
    let sb = Sandbox::new("loader-perms-none");
    clear_env();
    write_global(&sb, r#"model = "test""#);
    let cfg = load_config(None);
    assert!(cfg.permissions_layers.is_none());
}

#[test]
fn empty_permissions_section_no_layers() {
    let sb = Sandbox::new("loader-perms-empty");
    clear_env();
    write_global(&sb, "[permissions]\n");
    let cfg = load_config(None);
    assert!(cfg.permissions_layers.is_none());
}

#[test]
fn non_string_perm_entries_retained_for_fail_closed_validation() {
    let sb = Sandbox::new("loader-perms-invalid");
    clear_env();
    write_global(&sb, "[permissions]\ndeny = [\"Write(.env*)\", 42]\n");
    let cfg = load_config(None);
    let layers = cfg.permissions_layers.unwrap();
    assert_eq!(layers.len(), 1);
    assert_eq!(layers[0].deny, vec!["Write(.env*)", ""]);
    let checker = heddle::permissions::checker::PermissionChecker::new(
        ApprovalMode::FullAuto,
        Some(&layers),
        None,
    );
    assert!(checker.validation_error().unwrap().contains("deny[1]"));
}

#[test]
fn sandbox_runtime_categories_accept_empty_lists_and_reject_unknown_names() {
    use heddle::sandbox::DeveloperRuntime;

    let _sandbox = Sandbox::new("sandbox-runtime-categories");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    for (config, expected) in [
        (
            "[sandbox]\nruntimes = ['python', 'rust']",
            Ok(vec![DeveloperRuntime::Python, DeveloperRuntime::Rust]),
        ),
        ("[sandbox]\nruntimes = []", Ok(vec![])),
        (
            "[sandbox]\nruntimes = ['custom']",
            Err("sandbox.runtimes must be an array of rust, python, node, or go".into()),
        ),
    ] {
        std::fs::write(&path, config).unwrap();
        assert_eq!(load_config_from_file(&path).sandbox_runtimes, expected);
    }
}

#[test]
fn operator_hook_grant_is_bound_to_workspace_and_reviewed_file_bytes() {
    use sha2::{Digest, Sha384};
    let sb = Sandbox::new("loader-pinned-hooks");
    clear_env();
    let local = "[[hooks.session_start]]\ncommand = 'example'\n";
    let root = sb.project.canonicalize().unwrap();
    let digest = hex::encode(Sha384::digest(local.as_bytes()));
    write_global(
        &sb,
        &format!(
            "[trusted_hook_workspaces]\n'{}' = '{digest}'",
            root.display()
        ),
    );
    write_local(&sb, local);
    assert!(load_config(None).hooks.is_some());
    write_local(&sb, &local.replace("example", "changed"));
    assert!(load_config(None).hooks.is_none());
}
