//! Shared model discovery and selection text for the CLI and TUI.

use crate::config::loader::ProviderKind;
use crate::cost::pricing::{ModelPricing, ModelPricingInfo, RegistrySource};

pub(crate) struct ModelSelection {
    pub text: String,
    pub model: Option<String>,
}

pub(crate) async fn list_models(
    pricing: &ModelPricing,
    provider: ProviderKind,
    query: &str,
) -> String {
    if provider != ProviderKind::OpenRouter {
        return "Registry browsing is available for OpenRouter. Use /model <id> to switch on the current router.".into();
    }

    let query = query.trim();
    let models = match pricing.search_models(query, 0).await {
        Ok(models) => models,
        Err(error) => {
            return format!("Warning: could not fetch OpenRouter model registry: {error:#}")
        }
    };
    let mut lines = Vec::new();
    if let Some(notice) = disk_notice(pricing).await {
        lines.push(notice.into());
    }
    if models.is_empty() {
        lines.push(if query.is_empty() {
            "No OpenRouter models found.".into()
        } else {
            format!("No OpenRouter models matched {query:?}.")
        });
    } else {
        lines.push(format!(
            "{} OpenRouter models. Select with /model <id>.",
            models.len()
        ));
        lines.extend(models.iter().map(format_model_summary));
    }
    lines.join("\n")
}

pub(crate) async fn select_model(
    pricing: &ModelPricing,
    provider: ProviderKind,
    current: &str,
    requested: &str,
) -> ModelSelection {
    let requested = requested.trim();
    let selecting = !requested.is_empty();
    let id = if selecting { requested } else { current };
    let mut lines = Vec::new();
    if !selecting {
        lines.push(format!("Current model: {id}"));
    }
    if provider == ProviderKind::OpenRouter {
        let lookup = pricing.lookup_model(id).await;
        if let Some(notice) = disk_notice(pricing).await {
            lines.push(notice.into());
        }
        match lookup {
            Ok(Some(model)) => lines.push(format_model_summary(&model)),
            Ok(None) if selecting => lines.push(format!(
                "Warning: {id} was not found in the OpenRouter registry. Switching with the supplied ID."
            )),
            Ok(None) => lines.push("No OpenRouter registry metadata for the current model.".into()),
            Err(error) => {
                lines.push(format!("Warning: could not fetch OpenRouter model registry: {error:#}"));
                if selecting {
                    lines.push("Switching with the supplied ID.".into());
                }
            }
        }
        if matches!(id, "openrouter/free" | "openrouter/auto") {
            lines.push("The model is routed per request. Availability, limits, and pricing depend on the model served.".into());
        }
    }
    ModelSelection {
        text: lines.join("\n"),
        model: selecting.then(|| id.to_string()),
    }
}

async fn disk_notice(pricing: &ModelPricing) -> Option<&'static str> {
    (pricing.source().await == Some(RegistrySource::Disk))
        .then_some("Using a saved OpenRouter catalog. Prices and availability may have changed.")
}

pub(super) fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

fn format_model_summary(model: &ModelPricingInfo) -> String {
    let name: String = model.name.chars().filter(|ch| !ch.is_control()).collect();
    let modality: String = model
        .modality
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    let price = |price: Option<f64>| match price.map(|price| price * 1_000_000.0) {
        Some(0.0) => "$0/M".to_string(),
        Some(price) if price < 0.01 => format!("${price:.4}/M"),
        Some(price) => format!("${price:.2}/M"),
        None => "unknown".to_string(),
    };
    let tokens = |count| {
        if count == 0 {
            "unknown".to_string()
        } else {
            format_token_count(count)
        }
    };
    format!(
        "{} ({}) | in {} out {} | ctx {} | max out {} | {}",
        model.id,
        name,
        price(model.prompt_price),
        price(model.completion_price),
        tokens(model.context_length),
        tokens(model.max_completion_tokens),
        if modality.is_empty() {
            "unknown"
        } else {
            &modality
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_router_switch_preserves_id_and_skips_openrouter_catalog() {
        let pricing = ModelPricing::new("", Some("not-a-url"));
        let selection =
            select_model(&pricing, ProviderKind::Straitly, "old", "  Native-Alias  ").await;
        assert_eq!(selection.model.as_deref(), Some("Native-Alias"));
        assert!(selection.text.is_empty());
        let current = select_model(&pricing, ProviderKind::Straitly, "Native-Alias", "").await;
        assert_eq!(current.text, "Current model: Native-Alias");
        assert_eq!(current.model, None);
    }
}
