//! Cached model metadata from <https://models.dev>.

use std::{
    collections::HashMap,
    env, fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

use ante_protocol_shape::{Effort, Usage};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tempfile::NamedTempFile;

const CATALOG_URL: &str = "https://models.dev/catalog.json?type=all";
const CACHE_TTL: Duration = Duration::from_hours(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Catalog {
    #[serde(default)]
    providers: HashMap<String, Provider>,
    #[serde(default)]
    models: HashMap<String, Model>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SharedCatalog {
    state: Arc<tokio::sync::Mutex<SharedCatalogState>>,
}

#[derive(Debug, Default)]
struct SharedCatalogState {
    catalog: Option<Arc<Catalog>>,
    error: Option<String>,
}

impl SharedCatalog {
    async fn load_with<F, Fut>(&self, load: F) -> std::result::Result<Arc<Catalog>, String>
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = Result<Catalog, String>> + Send,
    {
        let mut state = self.state.lock().await;
        if let Some(catalog) = &state.catalog {
            return Ok(Arc::clone(catalog));
        }
        match load().await {
            Ok(catalog) => {
                let catalog = Arc::new(catalog);
                state.catalog = Some(Arc::clone(&catalog));
                state.error = None;
                Ok(catalog)
            }
            Err(error) => {
                state.error = Some(error.clone());
                Err(error)
            }
        }
    }

    pub(crate) fn cached(&self) -> Option<Arc<Catalog>> {
        self.state
            .try_lock()
            .ok()
            .and_then(|state| state.catalog.clone())
    }

    #[cfg(test)]
    async fn error(&self) -> Option<String> {
        self.state.lock().await.error.clone()
    }
}

pub(crate) fn shared_catalog() -> SharedCatalog {
    SharedCatalog::default()
}

pub(crate) async fn load_shared(
    catalog: &SharedCatalog,
) -> std::result::Result<Arc<Catalog>, String> {
    catalog
        .load_with(|| async {
            let client = CatalogClient::new().map_err(|error| format!("{error:#}"))?;
            client.load().await.map_err(|error| format!("{error:#}"))
        })
        .await
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Provider {
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    models: HashMap<String, Model>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Model {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    canonical_model_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    limit: Option<Limit>,
    #[serde(default)]
    cost: Option<Cost>,
    #[serde(default)]
    reasoning_options: Option<Vec<ReasoningOption>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ReasoningOption {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    values: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Limit {
    #[serde(default)]
    context: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Cost {
    #[serde(flatten)]
    base: Rates,
    #[serde(default)]
    tiers: Vec<CostTier>,
}

#[derive(Clone, Debug, Deserialize)]
struct Rates {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
struct CostTier {
    tier: TierCondition,
    #[serde(flatten)]
    rates: Rates,
}

#[derive(Clone, Debug, Deserialize)]
struct TierCondition {
    #[serde(rename = "type")]
    kind: String,
    size: Option<u32>,
}

impl Cost {
    /// Estimate USD from catalog prices, which are per million tokens.
    pub(crate) fn estimate_usd(&self, usage: Usage) -> Option<f64> {
        if usage.total() == 0 {
            return None;
        }
        let rates = self
            .tiers
            .iter()
            .filter_map(|tier| {
                let size = tier.tier.size?;
                (tier.tier.kind == "context" && usage.input_tokens > size)
                    .then_some((size, &tier.rates))
            })
            .max_by_key(|(size, _)| *size)
            .map_or(&self.base, |(_, rates)| rates);
        let input_rate = valid_rate(rates.input)?;
        let output_rate = valid_rate(rates.output)?;
        let input = usage.input_tokens;
        let cached_read = usage.cache_read_tokens.unwrap_or_default().min(input);
        let cached_write = usage
            .cache_write_tokens
            .unwrap_or_default()
            .min(input.saturating_sub(cached_read));
        let uncached = input.saturating_sub(cached_read + cached_write);
        let read_rate = valid_rate(rates.cache_read).unwrap_or(input_rate);
        let write_rate = valid_rate(rates.cache_write).unwrap_or(input_rate);
        let usd = (f64::from(uncached) * input_rate
            + f64::from(cached_read) * read_rate
            + f64::from(cached_write) * write_rate
            + f64::from(usage.output_tokens) * output_rate)
            / 1_000_000.0;
        usd.is_finite().then_some(usd)
    }

    pub(crate) fn display(&self) -> Option<String> {
        let input = valid_rate(self.base.input)?;
        let output = valid_rate(self.base.output)?;
        Some(format!("${input} in / ${output} out per 1M tokens"))
    }
}

fn valid_rate(rate: Option<f64>) -> Option<f64> {
    rate.filter(|value| value.is_finite() && *value >= 0.0)
}

#[derive(Clone, Debug)]
pub(crate) struct ModelInfo {
    pub(crate) name: Option<String>,
    pub(crate) context_limit: Option<u32>,
    pub(crate) cost: Option<Cost>,
    pub(crate) supported_efforts: Option<Vec<Effort>>,
}

impl Catalog {
    pub(crate) fn find_model(
        &self,
        provider_id: &str,
        base_url: Option<&str>,
        model_id: &str,
    ) -> Option<ModelInfo> {
        let (provider, lookup_id) = if let Some(provider) = self.provider(provider_id, base_url) {
            (Some(provider), model_id)
        } else if provider_id == "openai-compatible"
            && let Some((prefix, id)) = model_id.split_once(':')
        {
            let upstream = match prefix {
                "opencodego" | "opencodego-fx" => "opencode-go",
                "ms" => "alibaba",
                "tr" => "tokenrouter",
                other => other,
            };
            (self.providers.get(upstream), id)
        } else {
            (None, model_id)
        };
        if let Some(provider) = provider
            && let Some(model) = Self::find_provider_model(provider, lookup_id)
        {
            return Some(model.info_with_canonical(&self.models));
        }
        let canonical_id = if self.models.contains_key(model_id) {
            Some(model_id)
        } else if provider_id == "openai-compatible" {
            model_id.split_once(':').map(|(_, id)| id)
        } else {
            None
        };
        canonical_id
            .and_then(|id| self.models.get(id))
            .map(Model::info)
    }

    fn find_provider_model<'a>(provider: &'a Provider, model_id: &str) -> Option<&'a Model> {
        provider.models.get(model_id).or_else(|| {
            let mut matches = provider.models.values().filter(|model| {
                model.id.as_deref() == Some(model_id)
                    || model.canonical_model_id.as_deref() == Some(model_id)
            });
            let model = matches.next()?;
            matches.next().is_none().then_some(model)
        })
    }

    fn provider(&self, provider_id: &str, base_url: Option<&str>) -> Option<&Provider> {
        let normalized = match provider_id {
            "gemini" => "google",
            other => other,
        };
        if provider_id != "openai-compatible" {
            return self.providers.get(normalized);
        }
        let base_url = base_url?.trim_end_matches('/');
        let mut matches = self.providers.values().filter(|provider| {
            provider
                .api
                .as_deref()
                .is_some_and(|api| api.trim_end_matches('/') == base_url)
        });
        let provider = matches.next()?;
        matches.next().is_none().then_some(provider)
    }

    pub(crate) fn enrich_models(
        &self,
        provider_id: &str,
        base_url: Option<&str>,
        models: &mut [ante_protocol_shape::ModelSpec],
    ) -> HashMap<String, String> {
        let mut details = HashMap::new();
        for model in models {
            let Some(info) = self.find_model(provider_id, base_url, &model.id) else {
                continue;
            };
            model.context_limit = model
                .context_limit
                .filter(|limit| *limit > 0)
                .or(info.context_limit);
            model.display_name = model.display_name.take().or(info.name);
            if model.supported_efforts.is_none() {
                model.supported_efforts.clone_from(&info.supported_efforts);
            }
            if let Some(price) = info.cost.and_then(|cost| cost.display()) {
                details.insert(model.id.clone(), price);
            }
        }
        details
    }
}

impl Model {
    fn context_limit(&self) -> Option<u32> {
        self.limit
            .as_ref()
            .and_then(|limit| limit.context)
            .and_then(|limit| u32::try_from(limit).ok())
            .filter(|limit| *limit > 0)
    }

    fn info(&self) -> ModelInfo {
        ModelInfo {
            name: self.name.clone(),
            context_limit: self.context_limit(),
            cost: self.cost.clone(),
            supported_efforts: Some(self.supported_efforts()),
        }
    }

    fn info_with_canonical(&self, models: &HashMap<String, Model>) -> ModelInfo {
        let mut info = self.info();
        if info.context_limit.is_none() {
            info.context_limit = self
                .canonical_model_id
                .as_deref()
                .and_then(|canonical| models.get(canonical))
                .and_then(Model::context_limit);
        }
        info
    }

    fn supported_efforts(&self) -> Vec<Effort> {
        let mut levels = Vec::new();
        for option in self.reasoning_options.iter().flatten() {
            if option.kind != "effort" {
                continue;
            }
            for value in option.values.iter().flatten() {
                if let Some(level) = catalog_effort(value)
                    && !levels.contains(&level)
                {
                    levels.push(level);
                }
            }
        }
        levels.sort();
        levels.dedup();
        levels
    }
}

fn catalog_effort(value: &str) -> Option<Effort> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" | "min" | "minimal" => Some(Effort::Min),
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::XHigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CatalogClient {
    cache_path: PathBuf,
    endpoint: String,
    http: reqwest::Client,
}

impl CatalogClient {
    pub(crate) fn new() -> Result<Self> {
        let cache_dir = env::var_os("XDG_CACHE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(|home| PathBuf::from(home).join(".cache"))
            })
            .context("Set HOME or XDG_CACHE_HOME to cache models.dev data")?;
        Self::with_paths(
            cache_dir.join("kmet/models.dev/catalog.json"),
            CATALOG_URL.to_string(),
        )
    }

    fn with_paths(cache_path: PathBuf, endpoint: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("kmet/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("Build models.dev HTTP client")?;
        Ok(Self {
            cache_path,
            endpoint,
            http,
        })
    }

    pub(crate) async fn load(&self) -> Result<Catalog> {
        self.load_with_cache_ttl(CACHE_TTL).await
    }

    async fn load_with_cache_ttl(&self, cache_ttl: Duration) -> Result<Catalog> {
        self.load_with(cache_ttl, async {
            let response = self
                .http
                .get(&self.endpoint)
                .send()
                .await
                .context("Request models.dev catalog")?
                .error_for_status()
                .context("models.dev catalog returned an error status")?;
            Ok(response
                .bytes()
                .await
                .context("Read models.dev catalog response")?
                .to_vec())
        })
        .await
    }

    async fn load_with<F>(&self, cache_ttl: Duration, fetch: F) -> Result<Catalog>
    where
        F: Future<Output = Result<Vec<u8>>>,
    {
        let cached = self.read_cache();
        let stale = match cached {
            Some((catalog, modified)) if is_fresh(modified, cache_ttl) => return Ok(catalog),
            Some((catalog, _)) => Some(catalog),
            None => None,
        };

        let downloaded = async {
            let bytes = fetch.await?;
            let catalog: Catalog =
                serde_json::from_slice(&bytes).context("Parse models.dev catalog response")?;
            ensure!(!catalog.providers.is_empty(), "models.dev catalog is empty");
            let _ = self.write_cache(&bytes);
            Ok::<_, anyhow::Error>(catalog)
        }
        .await;

        match downloaded {
            Ok(catalog) => Ok(catalog),
            Err(error) => stale.ok_or(error),
        }
    }

    fn read_cache(&self) -> Option<(Catalog, SystemTime)> {
        let metadata = fs::metadata(&self.cache_path).ok()?;
        let modified = metadata.modified().ok()?;
        let bytes = fs::read(&self.cache_path).ok()?;
        let catalog: Catalog = serde_json::from_slice(&bytes).ok()?;
        (!catalog.providers.is_empty()).then_some((catalog, modified))
    }

    fn write_cache(&self, bytes: &[u8]) -> Result<()> {
        let parent = self
            .cache_path
            .parent()
            .context("Catalog cache has no parent")?;
        fs::create_dir_all(parent).context("Create models.dev cache directory")?;
        let mut temp = NamedTempFile::new_in(parent).context("Create temporary catalog cache")?;
        std::io::Write::write_all(&mut temp, bytes).context("Write temporary catalog cache")?;
        temp.persist(&self.cache_path)
            .map_err(|error| error.error)
            .context("Replace models.dev cache")?;
        Ok(())
    }
}

fn is_fresh(modified: SystemTime, cache_ttl: Duration) -> bool {
    modified.elapsed().is_ok_and(|age| age <= cache_ttl)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    const CATALOG: &str = r#"{
        "providers": {
            "openai": {
                "api": "https://api.openai.com/v1",
                "models": {
                    "gpt-test": {
                        "id": "gpt-test",
                        "name": "Test GPT",
                        "reasoning": true,
                        "reasoning_options": [
                            {"type": "toggle"},
                            {"type": "effort", "values": ["none", "low", "medium", "high", "xhigh", "max"]}
                        ],
                        "limit": {"context": 128000},
                        "cost": {"input": 1.0, "output": 2.0, "cache_read": 0.2}
                    }
                }
            },
            "openrouter": {
                "api": "https://openrouter.ai/api/v1",
                "models": {
                    "vendor/gpt-test": {
                        "id": "vendor/gpt-test",
                        "canonical_model_id": "vendor/gpt-test",
                        "name": "Hosted GPT",
                        "reasoning": true,
                        "reasoning_options": [
                            {"type": "effort", "values": ["low", "high"]}
                        ],
                        "limit": {"context": 64000},
                        "cost": {"input": 0.5, "output": 1.5}
                    },
                    "canonical-alias": {
                        "id": "canonical-alias",
                        "canonical_model_id": "vendor/canonical-model",
                        "name": "Canonical Alias"
                    }
                }
            },
            "google": {
                "models": {
                    "gemini-test": {
                        "id": "gemini-test",
                        "name": "Gemini Test",
                        "limit": {"context": 100000},
                        "cost": {"input": 0.1, "output": 0.3}
                    }
                }
            }
        },
        "models": {
            "vendor/canonical-model": {
                "id": "vendor/canonical-model",
                "name": "Canonical Model",
                "limit": {"context": 999000}
            },
            "vendor/canonical-only": {
                "id": "vendor/canonical-only",
                "name": "Canonical Only",
                "limit": {"context": 250000}
            }
        }
    }"#;

    #[test]
    fn finds_model_by_provider_and_compatible_base_url() -> Result<()> {
        let catalog: Catalog = serde_json::from_str(CATALOG)?;
        let native = catalog
            .find_model("openai", None, "gpt-test")
            .context("OpenAI model")?;
        assert_eq!(native.name.as_deref(), Some("Test GPT"));
        assert_eq!(native.context_limit, Some(128_000));
        assert_eq!(
            native.supported_efforts,
            Some(vec![
                Effort::Min,
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::XHigh,
                Effort::Max,
            ])
        );

        let compatible = catalog
            .find_model(
                "openai-compatible",
                Some("https://openrouter.ai/api/v1"),
                "vendor/gpt-test",
            )
            .context("OpenRouter model")?;
        assert_eq!(compatible.name.as_deref(), Some("Hosted GPT"));
        assert_eq!(compatible.context_limit, Some(64_000));
        assert_eq!(
            compatible.supported_efforts,
            Some(vec![Effort::Low, Effort::High])
        );

        let gemini = catalog
            .find_model("gemini", None, "gemini-test")
            .context("Gemini model")?;
        assert_eq!(gemini.context_limit, Some(100_000));
        assert_eq!(gemini.supported_efforts, Some(Vec::new()));
        Ok(())
    }

    #[test]
    fn finds_context_limit_by_canonical_model_name() -> Result<()> {
        let catalog: Catalog = serde_json::from_str(CATALOG)?;
        let alias = catalog
            .find_model("openrouter", None, "canonical-alias")
            .context("provider alias model")?;
        assert_eq!(alias.context_limit, Some(999_000));
        assert_eq!(alias.name.as_deref(), Some("Canonical Alias"));

        let direct = catalog
            .find_model("openai-compatible", None, "vendor/canonical-only")
            .context("direct canonical model")?;
        assert_eq!(direct.context_limit, Some(250_000));
        assert_eq!(direct.name.as_deref(), Some("Canonical Only"));

        let prefixed = catalog
            .find_model(
                "openai-compatible",
                None,
                "custom-provider:vendor/canonical-only",
            )
            .context("prefixed canonical model")?;
        assert_eq!(prefixed.context_limit, Some(250_000));
        Ok(())
    }

    #[test]
    fn enrich_models_uses_canonical_context_limit_when_provider_lacks_one() -> Result<()> {
        let catalog: Catalog = serde_json::from_str(CATALOG)?;
        let mut models = vec![ante_protocol_shape::ModelSpec {
            id: "canonical-alias".into(),
            ..Default::default()
        }];
        catalog.enrich_models("openrouter", None, &mut models);
        assert_eq!(models[0].context_limit, Some(999_000));
        Ok(())
    }

    #[test]
    fn enrich_models_applies_catalog_effort_ladders() -> Result<()> {
        let catalog: Catalog = serde_json::from_str(CATALOG)?;
        let mut models = vec![
            ante_protocol_shape::ModelSpec {
                id: "gpt-test".into(),
                ..Default::default()
            },
            ante_protocol_shape::ModelSpec {
                id: "explicit".into(),
                supported_efforts: Some(vec![Effort::High]),
                ..Default::default()
            },
            ante_protocol_shape::ModelSpec {
                id: "unknown".into(),
                ..Default::default()
            },
        ];
        let mut explicit = models.remove(1);
        explicit.id = "gpt-test".into();
        models.push(explicit);
        catalog.enrich_models("openai", None, &mut models);
        assert_eq!(
            models[0].supported_efforts,
            Some(vec![
                Effort::Min,
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::XHigh,
                Effort::Max,
            ])
        );
        assert_eq!(models[1].supported_efforts, None);
        assert_eq!(models[2].supported_efforts, Some(vec![Effort::High]));
        Ok(())
    }

    #[test]
    fn estimates_cost_with_cache_rates_and_displays_rates() -> Result<()> {
        let catalog: Catalog = serde_json::from_str(CATALOG)?;
        let cost = catalog
            .find_model("openai", None, "gpt-test")
            .and_then(|info| info.cost)
            .context("OpenAI pricing")?;
        let usage = Usage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_tokens: Some(100_000),
            cache_write_tokens: Some(50_000),
        };
        assert_eq!(cost.estimate_usd(usage), Some(2.92));
        assert_eq!(
            cost.display().as_deref(),
            Some("$1 in / $2 out per 1M tokens")
        );
        Ok(())
    }

    #[test]
    fn uses_long_context_rates_only_above_the_threshold() -> Result<()> {
        let cost: Cost = serde_json::from_str(
            r#"{
            "input": 1, "output": 2,
            "tiers": [{"input": 4, "output": 8, "tier": {"type": "context", "size": 500000}}]
        }"#,
        )?;
        assert_eq!(cost.estimate_usd(Usage::new(500_000, 1_000_000)), Some(2.5));
        assert_eq!(
            cost.estimate_usd(Usage::new(1_000_000, 1_000_000)),
            Some(12.0)
        );
        assert_eq!(cost.estimate_usd(Usage::default()), None);
        Ok(())
    }

    #[tokio::test]
    async fn downloads_and_replaces_a_stale_cache() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("catalog.json");
        fs::write(&path, r#"{"providers":{"old":{}}}"#)?;
        let client =
            CatalogClient::with_paths(path.clone(), "https://unused.invalid/catalog".into())?;
        let catalog = client
            .load_with(Duration::ZERO, async { Ok(CATALOG.as_bytes().to_vec()) })
            .await?;
        assert!(catalog.find_model("openai", None, "gpt-test").is_some());
        assert_eq!(fs::read_to_string(path)?, CATALOG);

        let cached = client
            .load_with(Duration::from_hours(3), async {
                Err(anyhow::anyhow!("fresh cache must not fetch"))
            })
            .await?;
        assert!(cached.find_model("openai", None, "gpt-test").is_some());
        Ok(())
    }

    #[test]
    fn cache_ttl_expires_after_three_hours() {
        assert!(is_fresh(
            SystemTime::now() - Duration::from_secs(3 * 60 * 60 - 1),
            CACHE_TTL
        ));
        assert!(!is_fresh(
            SystemTime::now() - Duration::from_secs(3 * 60 * 60 + 1),
            CACHE_TTL
        ));
    }

    #[tokio::test]
    async fn fresh_cache_avoids_network_request() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("catalog.json");
        fs::write(&path, CATALOG)?;
        let client = CatalogClient::with_paths(path, "https://unused.invalid/catalog".into())?;
        let catalog = client
            .load_with(Duration::from_hours(3), async {
                Err(anyhow::anyhow!("fresh cache must not fetch"))
            })
            .await?;
        assert!(catalog.find_model("openai", None, "gpt-test").is_some());
        Ok(())
    }

    #[tokio::test]
    async fn stale_cache_is_used_when_refresh_fails() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("catalog.json");
        fs::write(&path, CATALOG)?;
        let client = CatalogClient::with_paths(path, "https://unused.invalid/catalog".into())?;
        let catalog = client
            .load_with(Duration::ZERO, async {
                Err(anyhow::anyhow!("network unavailable"))
            })
            .await?;
        assert!(catalog.find_model("openai", None, "gpt-test").is_some());
        Ok(())
    }

    #[tokio::test]
    async fn shared_catalog_retries_after_initial_failure() -> Result<()> {
        let shared = SharedCatalog::default();
        let failed = shared
            .load_with(|| async { Err("temporary outage".to_string()) })
            .await;
        assert!(failed.is_err());
        assert_eq!(shared.error().await.as_deref(), Some("temporary outage"));
        assert!(shared.cached().is_none());

        let catalog: Catalog = serde_json::from_str(CATALOG)?;
        let loaded = shared
            .load_with(move || {
                let catalog = catalog.clone();
                async move { Ok(catalog) }
            })
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(loaded.find_model("openai", None, "gpt-test").is_some());
        assert!(shared.cached().is_some());
        assert_eq!(shared.error().await, None);
        Ok(())
    }
}
