//! Model pricing data fetched from the OpenRouter `/models` endpoint.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

pub(crate) const OPENROUTER_API_URL: &str = "https://openrouter.ai/api/v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelPricingInfo {
    pub id: String,
    pub name: String,
    pub prompt_price: Option<f64>,
    pub completion_price: Option<f64>,
    pub context_length: u64,
    pub max_completion_tokens: u64,
    pub modality: String,
    pub supported_parameters: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ApiModelEntry {
    id: String,
    name: Option<String>,
    pricing: Option<ApiPricing>,
    context_length: Option<u64>,
    top_provider: Option<ApiTopProvider>,
    architecture: Option<ApiArchitecture>,
    supported_parameters: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct ApiPricing {
    prompt: Option<Value>,
    completion: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ApiTopProvider {
    context_length: Option<u64>,
    max_completion_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ApiArchitecture {
    modality: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiModelsResponse {
    data: Vec<ApiModelEntry>,
}

#[derive(Clone)]
pub struct ModelPricing {
    inner: Arc<Mutex<Option<Catalog>>>,
    api_key: String,
    base_url: String,
    cache_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrySource {
    Live,
    Disk,
}

struct Catalog {
    models: HashMap<String, ModelPricingInfo>,
    source: RegistrySource,
}

#[derive(Serialize, Deserialize)]
struct Snapshot<T> {
    endpoint: String,
    models: T,
}

impl ModelPricing {
    pub fn new(api_key: impl Into<String>, base_url: Option<&str>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            api_key: api_key.into(),
            base_url: base_url
                .unwrap_or(OPENROUTER_API_URL)
                .trim_end_matches('/')
                .to_string(),
            cache_path: None,
        }
    }

    pub fn with_cache(mut self, cache_path: PathBuf) -> Self {
        self.cache_path = Some(cache_path);
        self
    }

    pub async fn source(&self) -> Option<RegistrySource> {
        self.inner
            .lock()
            .await
            .as_ref()
            .map(|catalog| catalog.source)
    }

    pub async fn cached_model(&self, model_id: &str) -> Option<ModelPricingInfo> {
        self.inner
            .lock()
            .await
            .as_ref()?
            .models
            .get(model_id)
            .cloned()
    }

    pub async fn get_model(&self, model_id: &str) -> Option<ModelPricingInfo> {
        self.lookup_model(model_id).await.ok().flatten()
    }

    pub async fn lookup_model(&self, model_id: &str) -> Result<Option<ModelPricingInfo>> {
        self.ensure_loaded().await?;
        Ok(self.cached_model(model_id).await)
    }

    pub async fn get_all_models(&self) -> Vec<ModelPricingInfo> {
        self.list_models().await.unwrap_or_default()
    }

    pub async fn list_models(&self) -> Result<Vec<ModelPricingInfo>> {
        self.ensure_loaded().await?;
        let guard = self.inner.lock().await;
        Ok(guard
            .as_ref()
            .map(|catalog| catalog.models.values().cloned().collect())
            .unwrap_or_default())
    }

    pub async fn search_models(&self, query: &str, limit: usize) -> Result<Vec<ModelPricingInfo>> {
        let query = query.trim().to_lowercase();
        let mut models = self.list_models().await?;
        if !query.is_empty() {
            models.retain(|m| {
                m.id.to_lowercase().contains(&query) || m.name.to_lowercase().contains(&query)
            });
        }
        models.sort_by(|a, b| a.id.cmp(&b.id));
        if limit > 0 {
            models.truncate(limit);
        }
        Ok(models)
    }

    pub async fn estimate_cost(
        &self,
        model_id: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
    ) -> Option<f64> {
        let model = self.get_model(model_id).await?;
        Some(
            prompt_tokens as f64 * model.prompt_price?
                + completion_tokens as f64 * model.completion_price?,
        )
    }

    pub async fn is_loaded(&self) -> bool {
        self.inner.lock().await.is_some()
    }

    async fn ensure_loaded(&self) -> Result<()> {
        // Hold the lock across the fetch so concurrent callers dedupe to a
        // single network round-trip (mirrors TS in-flight Promise sharing).
        let mut guard = self.inner.lock().await;
        if guard.is_some() {
            return Ok(());
        }
        let (models, source) = match self.fetch_models().await {
            Ok(models) => {
                if let Some(path) = &self.cache_path {
                    if let Err(error) = self.save_snapshot(path, &models) {
                        tracing::warn!(%error, "could not save OpenRouter registry snapshot");
                    }
                }
                (models, RegistrySource::Live)
            }
            Err(live_error) => {
                let Some(path) = &self.cache_path else {
                    return Err(live_error);
                };
                match self.load_snapshot(path).await {
                    Ok(models) => (models, RegistrySource::Disk),
                    Err(cache_error) => {
                        return Err(live_error
                            .context(format!("No usable registry snapshot: {cache_error}")))
                    }
                }
            }
        };
        *guard = Some(Catalog { models, source });
        Ok(())
    }

    fn save_snapshot(&self, path: &Path, models: &HashMap<String, ModelPricingInfo>) -> Result<()> {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(
            file.as_file_mut(),
            &Snapshot {
                endpoint: self.base_url.clone(),
                models,
            },
        )?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    async fn load_snapshot(&self, path: &Path) -> Result<HashMap<String, ModelPricingInfo>> {
        let data = tokio::fs::read(path).await?;
        let snapshot: Snapshot<HashMap<String, ModelPricingInfo>> = serde_json::from_slice(&data)?;
        anyhow::ensure!(
            snapshot.endpoint == self.base_url,
            "registry snapshot belongs to another endpoint"
        );
        Ok(snapshot.models)
    }

    async fn fetch_models(&self) -> Result<HashMap<String, ModelPricingInfo>> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        let mut request = client
            .get(format!("{}/models", self.base_url))
            .header(reqwest::header::ACCEPT, "application/json");
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let resp = request.send().await.map_err(reqwest::Error::without_url)?;
        if !resp.status().is_success() {
            return Err(anyhow!("Models API returned {}", resp.status()));
        }
        let parsed: ApiModelsResponse = resp.json().await.map_err(reqwest::Error::without_url)?;
        let mut map = HashMap::new();
        for entry in parsed.data {
            anyhow::ensure!(
                !entry.id.trim().is_empty() && !entry.id.chars().any(char::is_control),
                "Models API returned an invalid model ID"
            );
            let top = entry.top_provider.as_ref();
            let pricing = entry.pricing.as_ref();
            let previous = map.insert(
                entry.id.clone(),
                ModelPricingInfo {
                    name: entry
                        .name
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| entry.id.clone()),
                    id: entry.id,
                    prompt_price: parse_price(pricing.and_then(|price| price.prompt.as_ref())),
                    completion_price: parse_price(
                        pricing.and_then(|price| price.completion.as_ref()),
                    ),
                    context_length: entry
                        .context_length
                        .filter(|length| *length > 0)
                        .or_else(|| top.and_then(|top| top.context_length))
                        .unwrap_or_default(),
                    max_completion_tokens: top
                        .and_then(|top| top.max_completion_tokens)
                        .unwrap_or_default(),
                    modality: entry
                        .architecture
                        .and_then(|arch| arch.modality)
                        .unwrap_or_default(),
                    supported_parameters: entry.supported_parameters.unwrap_or_default(),
                },
            );
            anyhow::ensure!(
                previous.is_none(),
                "Models API returned duplicate model IDs"
            );
        }
        Ok(map)
    }
}

fn parse_price(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|price| price.is_finite() && *price >= 0.0)
}
