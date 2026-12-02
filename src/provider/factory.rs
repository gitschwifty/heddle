//! Build the bundle of `(main, weak, editor)` providers from provider settings.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use serde_json::{Map, Value};

use super::openrouter::{create_openrouter_provider, create_straitly_provider};
use super::settings::{OpenRouterRoutingMode, ProviderKind, ProviderSettings};
use super::types::{Provider, ProviderConfig, RetryConfig};
use crate::credentials::resolve_credential;

const STRAITLY_BASE_URL: &str = "https://api.straitly.ai/v1";

#[derive(Clone)]
pub struct Providers {
    pub main: Arc<dyn Provider>,
    pub weak: Option<Arc<dyn Provider>>,
    pub editor: Option<Arc<dyn Provider>>,
    pub(crate) api_key: String,
}

fn request_params(config: &ProviderSettings, model: &str) -> Option<Value> {
    let mut map = Map::new();
    if let Some(mt) = config.max_tokens {
        map.insert("max_tokens".into(), Value::Number(mt.into()));
    }
    if let Some(t) = config.temperature {
        if let Some(n) = serde_json::Number::from_f64(t) {
            map.insert("temperature".into(), Value::Number(n));
        }
    }
    if config.provider == ProviderKind::OpenRouter {
        let mut provider = Map::new();
        if config.openrouter_routing == OpenRouterRoutingMode::Nitro {
            provider.insert("sort".into(), Value::String("throughput".into()));
        }
        let ignored: BTreeSet<_> = config
            .openrouter_provider_ignore
            .iter()
            .chain(
                config
                    .openrouter_model_provider_ignore
                    .get(model)
                    .into_iter()
                    .flatten(),
            )
            .map(|provider| provider.trim())
            .filter(|provider| !provider.is_empty())
            .collect();
        if !ignored.is_empty() {
            provider.insert(
                "ignore".into(),
                Value::Array(
                    ignored
                        .into_iter()
                        .map(|value| Value::String(value.into()))
                        .collect(),
                ),
            );
        }
        if !provider.is_empty() {
            map.insert("provider".into(), Value::Object(provider));
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

pub fn create_providers(settings: impl Into<ProviderSettings>) -> Result<Providers> {
    let config = settings.into();
    let credential = match config.provider {
        ProviderKind::OpenRouter => config.openrouter_credential.as_deref(),
        ProviderKind::Straitly => config.straitly_credential.as_deref(),
    };
    let api_key = credential
        .and_then(|reference| resolve_credential(reference).ok())
        .or_else(|| config.api_key.clone())
        .ok_or_else(|| anyhow!("{} credential is required", router_name(config.provider)))?;
    crate::secret_io::register_credential(&api_key);
    let build = |model: &str| create_provider_for_model(&config, model, &api_key);

    let main = build(&config.model);
    let weak = config.weak_model.as_deref().map(build);
    let editor = config.editor_model.as_deref().map(build);

    Ok(Providers {
        main,
        weak,
        editor,
        api_key,
    })
}

pub(crate) fn create_provider_for_model(
    config: &ProviderSettings,
    model: &str,
    api_key: &str,
) -> Arc<dyn Provider> {
    let params = request_params(config, model);
    let model = if config.provider == ProviderKind::OpenRouter
        && config.openrouter_routing == OpenRouterRoutingMode::Exacto
        && !model.ends_with(":exacto")
    {
        format!("{model}:exacto")
    } else {
        model.to_string()
    };
    let provider_config = ProviderConfig {
        api_key: api_key.to_owned(),
        model,
        base_url: config.base_url.clone().or_else(|| {
            (config.provider == ProviderKind::Straitly).then(|| STRAITLY_BASE_URL.to_string())
        }),
        request_params: params,
        app_attribution: config.app_attribution.clone(),
        retry: Some(RetryConfig::default()),
        stream_idle_timeout_secs: config.stream_idle_timeout_secs,
        stream_progress_timeout_secs: config.stream_progress_timeout_secs,
    };
    match config.provider {
        ProviderKind::OpenRouter => create_openrouter_provider(provider_config),
        ProviderKind::Straitly => create_straitly_provider(provider_config),
    }
}

fn router_name(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::OpenRouter => "OpenRouter router",
        ProviderKind::Straitly => "Straitly router",
    }
}

#[cfg(test)]
mod tests {
    use super::request_params;
    use super::{ProviderKind, ProviderSettings};

    #[test]
    fn openrouter_provider_ignores_merge_global_and_model_values() {
        let mut config = ProviderSettings {
            provider: ProviderKind::OpenRouter,
            openrouter_provider_ignore: vec!["relace".into(), "deepinfra".into()],
            ..ProviderSettings::default()
        };
        config.openrouter_model_provider_ignore.insert(
            "deepseek/deepseek-v4-flash".into(),
            vec!["relace".into(), "novita".into()],
        );
        let params = request_params(&config, "deepseek/deepseek-v4-flash").unwrap();
        assert_eq!(
            params["provider"]["ignore"],
            serde_json::json!(["deepinfra", "novita", "relace"])
        );
    }
}
