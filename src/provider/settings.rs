//! Inputs to provider construction, independent of session and tool settings.
use super::types::AppAttribution;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpenRouterRoutingMode {
    #[default]
    Balanced,
    Nitro,
    Exacto,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[default]
    OpenRouter,
    Straitly,
}

impl ProviderKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::OpenRouter => "openrouter",
            Self::Straitly => "straitly",
        }
    }
}

impl std::str::FromStr for ProviderKind {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "openrouter" => Ok(Self::OpenRouter),
            "straitly" => Ok(Self::Straitly),
            _ => Err(()),
        }
    }
}

impl std::str::FromStr for OpenRouterRoutingMode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "balanced" => Ok(Self::Balanced),
            "nitro" => Ok(Self::Nitro),
            "exacto" => Ok(Self::Exacto),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Default)]
pub struct ProviderSettings {
    pub api_key: Option<String>,
    pub openrouter_credential: Option<String>,
    pub straitly_credential: Option<String>,
    pub provider: ProviderKind,
    pub model: String,
    pub weak_model: Option<String>,
    pub editor_model: Option<String>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub base_url: Option<String>,
    pub app_attribution: Option<AppAttribution>,
    pub openrouter_routing: OpenRouterRoutingMode,
    pub stream_idle_timeout_secs: Option<u64>,
    pub stream_progress_timeout_secs: Option<u64>,
    pub openrouter_provider_ignore: Vec<String>,
    pub openrouter_model_provider_ignore: BTreeMap<String, Vec<String>>,
}
