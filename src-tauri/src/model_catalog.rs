mod capabilities;
#[cfg(test)]
mod capabilities_tests;

use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct CatalogPreferences {
    pub context_window: Option<i64>,
    pub service_tier: Option<String>,
    pub lite_preserves_search: bool,
}

const MODELS_TIMEOUT: Duration = Duration::from_secs(20);
#[derive(Debug)]
pub struct ModelCatalog {
    pub bytes: Vec<u8>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ProviderModels {
    pub base: String,
    path: &'static str,
    ids: Vec<String>,
    limits: BTreeMap<String, u64>,
    inputs: BTreeMap<String, Value>,
    capabilities: BTreeMap<String, Value>,
}

#[derive(Default, serde::Deserialize)]
struct Catalog {
    models_path: Option<String>,
    models: Vec<Value>,
}

#[cfg(test)]
pub fn fetch(api_url: &str, api_key: &str) -> Result<ModelCatalog, Box<dyn Error>> {
    fetch_with_auth(api_url, api_key, "openai_responses", None, None)
}

pub fn fetch_with_auth(
    api_url: &str,
    api_key: &str,
    protocol: &str,
    prefetched: Option<ProviderModels>,
    previous: Option<&[u8]>,
) -> Result<ModelCatalog, Box<dyn Error>> {
    let client = crate::network::blocking_builder(MODELS_TIMEOUT)?
        .user_agent(concat!("CSwitch/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let (saved, cache_error) = match previous.map(serde_json::from_slice::<Catalog>).transpose() {
        Ok(saved) => (saved.unwrap_or_default(), None),
        Err(error) => (Catalog::default(), Some(error)),
    };
    let anthropic_auth = protocol == "anthropic_messages";
    let mut models = match prefetched {
        Some(models) => models,
        None => fetch_provider_models(
            &client,
            api_url,
            api_key,
            anthropic_auth,
            saved.models_path.as_deref(),
        )?,
    };
    if protocol == "openai_responses"
        && models.ids.iter().any(|id| {
            id.starts_with("gpt-")
                && models
                    .capabilities
                    .get(id)
                    .and_then(|fields| fields.get("multi_agent_version"))
                    .is_none()
        })
    {
        // Some Responses providers return only ids from the normal listing.
        // A manifest is optional. It never changes model membership or order.
        enrich_codex_models(&client, api_url, api_key, &mut models, &saved.models);
    }
    let mut catalog = build_from_public_catalog(
        models,
        anthropic_auth,
        saved.models,
        || openai_models(&client),
        || public_registry(&client),
    )?;
    if let Some(error) = cache_error {
        catalog.warnings.push(format!(
            "旧模型目录无法读取，已用供应商返回的列表重新生成。\n{error}"
        ));
    }
    Ok(catalog)
}

fn model_paths(base: &str, preferred: Option<&str>) -> &'static [&'static str] {
    if base.ends_with("/v1") {
        &["/models"]
    } else if preferred == Some("/models") {
        &["/models", "/v1/models"]
    } else {
        &["/v1/models", "/models"]
    }
}

pub(crate) fn fetch_provider_models(
    client: &reqwest::blocking::Client,
    api_url: &str,
    api_key: &str,
    anthropic_auth: bool,
    preferred_path: Option<&str>,
) -> Result<ProviderModels, Box<dyn Error>> {
    let base = crate::config::api_base(api_url);
    // The saved hint only orders these paths; it never supplies a host for the provider key.
    let paths = model_paths(base, preferred_path);
    for (i, &path) in paths.iter().enumerate() {
        let endpoint = format!("{base}{path}");
        let mut limits = BTreeMap::new();
        let mut inputs = BTreeMap::new();
        let mut capabilities = BTreeMap::new();
        let mut after: Option<String> = None;
        let mut cursors = HashSet::new();
        let mut models = Vec::new();
        loop {
            let mut request = client.get(&endpoint);
            if let Some(cursor) = after.as_ref() {
                request = request.query(&[("after_id", cursor)]);
            }
            let response = if anthropic_auth {
                request
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01")
                    .send()
            } else {
                request.bearer_auth(api_key).send()
            }
            .map_err(|error| format!("连接模型列表失败 {endpoint}：{}", error.without_url()))?;
            if matches!(response.status().as_u16(), 404 | 405 | 410) && after.is_none() {
                break;
            }
            if !response.status().is_success() {
                return Err(
                    format!("模型列表请求失败 {endpoint}，返回 {}", response.status()).into(),
                );
            }
            // A web front end can return a 200 page for unknown paths. Never
            // change endpoints once a paginated list has started.
            let can_retry = after.is_none() && i + 1 < paths.len();
            let bytes = response
                .bytes()
                .map_err(|error| format!("读取模型列表失败 {endpoint}：{}", error.without_url()))?;
            let payload = match serde_json::from_slice::<Value>(&bytes) {
                Ok(body) => body,
                Err(_) if can_retry => break,
                Err(_) => return Err(format!("模型列表返回了非 JSON 内容：{endpoint}").into()),
            };
            let Some(list) = payload
                .get("data")
                .or_else(|| payload.get("models"))
                .and_then(Value::as_array)
            else {
                if can_retry {
                    break;
                }
                return Err("模型列表缺少 data 或 models 数组".into());
            };
            for model in list {
                let id = model
                    .as_str()
                    .or_else(|| model.get("id").and_then(Value::as_str))
                    .or_else(|| model.get("slug").and_then(Value::as_str))
                    .ok_or("模型列表条目缺少模型编号")?;
                let id = id.trim();
                if anthropic_auth
                    && let Some(limit) = ["max_tokens", "max_output_tokens"]
                        .into_iter()
                        .find_map(|key| model[key].as_u64().filter(|n| *n > 0))
                {
                    limits.insert(id.to_string(), limit);
                }
                if let Some(modes) = input_modalities(&model["input_modalities"]) {
                    inputs.insert(id.to_owned(), json!(modes));
                }
                let fields = capabilities::provider(model);
                if !fields.is_empty() {
                    capabilities.insert(id.to_owned(), Value::Object(fields));
                }
                models.push(id.to_string());
            }
            if payload["has_more"] != true {
                return Ok(ProviderModels {
                    base: endpoint
                        .strip_suffix("/models")
                        .expect("model path")
                        .to_owned(),
                    path,
                    ids: models,
                    limits,
                    inputs,
                    capabilities,
                });
            }
            let cursor = payload["last_id"]
                .as_str()
                .ok_or("分页模型列表缺少 last_id")?
                .to_string();
            if !cursors.insert(cursor.clone()) || cursors.len() > 100 {
                return Err("模型列表分页游标重复或超过 100 页".into());
            }
            after = Some(cursor);
        }
    }
    Err("供应商的 /v1/models 与 /models 均不存在".into())
}

// Use the already verified list URL, never a URL supplied in a response or an old profile.
fn enrich_codex_models(
    client: &reqwest::blocking::Client,
    api_url: &str,
    api_key: &str,
    provider: &mut ProviderModels,
    previous: &[Value],
) {
    let endpoint = format!("{}{}", crate::config::api_base(api_url), provider.path);
    if endpoint != format!("{}/models", provider.base) {
        return;
    }
    let fetched = client
        .get(endpoint)
        .query(&[("format", "codex")])
        .bearer_auth(api_key)
        .timeout(Duration::from_secs(4))
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(|r| r.json::<Catalog>());
    let rows = match &fetched {
        Ok(manifest) => &manifest.models[..],
        Err(_) => previous,
    };
    let ids = provider
        .ids
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    for row in rows {
        let Some(id) = row["slug"].as_str().filter(|id| ids.contains(id)) else {
            continue;
        };
        let (source, inputs) = if fetched.is_ok() {
            (row, &row["input_modalities"])
        } else {
            (
                &row["provider_capabilities"],
                &row["provider_input_modalities"],
            )
        };
        if let Some(modes) = input_modalities(inputs) {
            provider
                .inputs
                .entry(id.into())
                .or_insert_with(|| json!(modes));
        }
        let fields = capabilities::provider(source);
        if !fields.is_empty() {
            let entry = provider
                .capabilities
                .entry(id.into())
                .or_insert_with(|| json!({}));
            for (key, v) in fields {
                if entry.get(&key).is_none() {
                    entry[key] = v;
                }
            }
        }
    }
}

const DEFAULT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

#[derive(serde::Deserialize)]
struct Provider {
    api: Option<String>,
    models: BTreeMap<String, Model>,
}

#[derive(serde::Deserialize)]
struct Model {
    canonical_model_id: Option<String>,
    limit: Option<ModelLimit>,
    #[serde(default)]
    reasoning_options: Vec<ReasoningOption>,
}

#[derive(serde::Deserialize)]
struct ModelLimit {
    output: Option<u64>,
}

#[derive(serde::Deserialize)]
struct ReasoningOption {
    r#type: String,
    #[serde(default)]
    values: Vec<String>,
}

type Registry = BTreeMap<String, Provider>;

#[cfg(not(test))]
use self::registry as public_registry;

#[cfg(test)]
fn public_registry(_: &reqwest::blocking::Client) -> Result<Arc<Registry>, Box<dyn Error>> {
    Ok(Arc::new(Registry::new()))
}

fn registry(client: &reqwest::blocking::Client) -> Result<Arc<Registry>, Box<dyn Error>> {
    static CACHE: Mutex<Option<(Instant, Arc<Registry>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().map_err(|_| "模型库缓存锁异常")?;
    if let Some((time, data)) = &*cache
        && time.elapsed() < Duration::from_secs(3600)
    {
        return Ok(data.clone());
    }
    let bytes = client
        .get("https://models.dev/api.json")
        .send()?
        .error_for_status()?
        .bytes()?;
    let data = Arc::new(serde_json::from_slice::<Registry>(&bytes)?);
    *cache = Some((Instant::now(), data.clone()));
    Ok(data)
}

fn reasoning(slug: &str, efforts: &[&str]) -> Value {
    let levels = efforts
        .iter()
        .map(|effort| json!({"effort": effort, "description": effort}))
        .collect::<Vec<_>>();
    let mut info = json!({"slug":slug, "supported_reasoning_levels": levels});
    if let Some(default) = ["medium", "low", "high"]
        .into_iter()
        .find(|e| efforts.contains(e))
        .or_else(|| efforts.first().copied())
    {
        info["default_reasoning_level"] = json!(default);
    }
    info
}

fn endpoint(url: &str) -> String {
    url.trim_end_matches('/')
        .trim_end_matches("/v1")
        .to_ascii_lowercase()
}

fn registry_models(registry: &Registry, base: &str, ids: &[String]) -> Vec<Value> {
    let base = endpoint(base);
    let mut matches = BTreeMap::new();
    let wanted = ids
        .iter()
        .map(|id| id.trim().to_ascii_lowercase())
        .collect::<HashSet<_>>();
    for (provider, entry) in registry {
        let same_api = entry
            .api
            .as_deref()
            .is_some_and(|url| endpoint(url) == base);
        for (id, model) in &entry.models {
            let qualified = format!("{provider}/{id}");
            for key in [
                Some(id.as_str()),
                Some(qualified.as_str()),
                model.canonical_model_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                let normalized = key.to_ascii_lowercase();
                if !wanted.contains(&normalized) {
                    continue;
                }
                let efforts = model
                    .reasoning_options
                    .iter()
                    .filter(|o| o.r#type == "effort")
                    .flat_map(|o| &o.values)
                    .map(String::as_str)
                    .filter(|e| matches!(*e, "none" | "minimal") || DEFAULT_EFFORTS.contains(e))
                    .collect::<Vec<_>>();
                // Prefer the actual endpoint, then the publisher, then exact reseller IDs.
                let native = model
                    .canonical_model_id
                    .as_deref()
                    .and_then(|name| name.split_once('/'))
                    .is_some_and(|(owner, _)| owner == provider);
                let rank = (
                    same_api && key == id,
                    key == qualified,
                    native,
                    key == id,
                    !efforts.is_empty(),
                );
                if matches
                    .get(&normalized)
                    .is_none_or(|(previous, _)| rank > *previous)
                {
                    matches.insert(normalized, (rank, efforts));
                }
            }
        }
    }
    ids.iter()
        .filter_map(|id| {
            matches
                .get(&id.trim().to_ascii_lowercase())
                .map(|(_, efforts)| reasoning(id.trim(), efforts))
        })
        .collect()
}

fn openai_models(client: &reqwest::blocking::Client) -> Result<Vec<Value>, Box<dyn Error>> {
    let url =
        "https://raw.githubusercontent.com/openai/codex/main/codex-rs/models-manager/models.json";
    Ok(client
        .get(url)
        .timeout(Duration::from_secs(8))
        .send()?
        .error_for_status()?
        .json::<Catalog>()?
        .models)
}

fn saved_limits(models: &[Value]) -> BTreeMap<String, u64> {
    models
        .iter()
        .filter_map(|model| {
            let limit = model["max_output_tokens"].as_u64().filter(|n| *n > 0)?;
            Some((model["slug"].as_str()?.to_owned(), limit))
        })
        .collect()
}

pub(crate) fn output_limits(catalog: &[u8]) -> Result<BTreeMap<String, u64>, Box<dyn Error>> {
    Ok(saved_limits(
        &serde_json::from_slice::<Catalog>(catalog)?.models,
    ))
}

// Only use the selected provider's bound or an exact model from its publisher.
// Other resellers can impose different limits for the very same model ID.
fn fill_output_limits(registry: &Registry, models: &mut ProviderModels) {
    let base = endpoint(&models.base);
    let providers = registry
        .values()
        .filter(|provider| {
            provider
                .api
                .as_deref()
                .is_some_and(|url| endpoint(url) == base)
        })
        .collect::<Vec<_>>();
    let limit = |model: &Model| model.limit.as_ref()?.output.filter(|n| *n > 0);
    for id in &models.ids {
        if models.limits.contains_key(id) {
            continue;
        }
        // Providers with several plans on one URL may advertise different ceilings.
        let current = providers
            .iter()
            .filter_map(|provider| provider.models.get(id).and_then(limit))
            .min();
        let published = || {
            let (owner, slug) = id.split_once('/').unwrap_or(("anthropic", id.as_str()));
            registry.get(owner)?.models.get(slug).and_then(limit)
        };
        if let Some(bound) = current.or_else(published) {
            models.limits.insert(id.clone(), bound);
        }
    }
}

// Only emit tags that Codex accepts in its model catalog. Unknown tags (e.g.
// video) must not invalidate the entire catalog or become an empty restriction.
fn input_modalities(value: &Value) -> Option<Vec<&str>> {
    let mut modes = Vec::new();
    for mode in value.as_array()?.iter().filter_map(Value::as_str) {
        if matches!(mode, "text" | "image" | "audio") && !modes.contains(&mode) {
            modes.push(mode);
        }
    }
    (!modes.is_empty()).then_some(modes)
}

fn build_from_public_catalog(
    mut provider: ProviderModels,
    anthropic: bool,
    saved: Vec<Value>,
    load_openai: impl FnOnce() -> Result<Vec<Value>, Box<dyn Error>>,
    load_registry: impl FnOnce() -> Result<Arc<Registry>, Box<dyn Error>>,
) -> Result<ModelCatalog, Box<dyn Error>> {
    let mut warnings = Vec::new();
    let mut known = Vec::new();
    let mut published = BTreeMap::new();
    let mut published_capabilities = BTreeMap::new();
    if provider.ids.iter().any(|id| id.starts_with("gpt-")) {
        let fresh = match load_openai() {
            Ok(models) => {
                known = models;
                true
            }
            Err(error) => {
                warnings.push(format!("模型列表已获取，OpenAI 官方目录未更新。\n{error}"));
                known.extend(
                    saved
                        .iter()
                        .filter(|m| m["slug"].as_str().is_some_and(|id| id.starts_with("gpt-")))
                        .cloned(),
                );
                false
            }
        };
        for model in &known {
            let Some(id) = model["slug"].as_str() else {
                continue;
            };
            let (source, inputs) = if fresh {
                (model, &model["input_modalities"])
            } else {
                (
                    &model["published_capabilities"],
                    &model["published_input_modalities"],
                )
            };
            if let Some(modes) = input_modalities(inputs) {
                published.insert(id.to_owned(), json!(modes));
            }
            let fields = capabilities::published(source);
            if !fields.is_empty() {
                published_capabilities.insert(id.to_owned(), Value::Object(fields));
            }
        }
    }
    let missing = provider
        .ids
        .iter()
        .filter(|id| !known.iter().any(|m| m["slug"] == **id && has_levels(m)))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty()
        || (anthropic
            && provider
                .ids
                .iter()
                .any(|id| !provider.limits.contains_key(id)))
    {
        match load_registry() {
            Ok(data) => {
                known.extend(registry_models(&data, &provider.base, &missing));
                if anthropic {
                    fill_output_limits(&data, &mut provider);
                }
            }
            Err(error) => {
                warnings.push(format!("模型列表已获取，models.dev 未更新。已有模型沿用上次记录，未匹配的模型使用默认档位。\n{error}"));
                if anthropic {
                    for (id, limit) in saved_limits(&saved) {
                        provider.limits.entry(id).or_insert(limit);
                    }
                }
                known.extend(saved);
            }
        }
    }
    // Only the upstream list controls membership, even when metadata is offline.
    let mut models = model_entries(provider.ids, &known)?;
    for model in &mut models {
        let id = model["slug"]
            .as_str()
            .expect("model_info sets slug")
            .to_owned();
        let limit = provider.limits.get(&id);
        if let Some(fields) = provider.capabilities.remove(&id) {
            model["provider_capabilities"] = fields;
        }
        if let Some(fields) = published_capabilities.remove(&id) {
            model["published_capabilities"] = fields;
        }
        // Keep provenance in the private snapshot. Older CSwitch versions wrote
        // a synthetic input_modalities: [text] which is not a provider declaration.
        if let Some(modes) = provider.inputs.remove(&id) {
            model["provider_input_modalities"] = modes;
        } else if let Some(modes) = published.remove(&id) {
            model["published_input_modalities"] = modes;
        }
        if let Some(limit) = limit {
            model["max_output_tokens"] = json!(limit);
        }
    }
    Ok(ModelCatalog {
        bytes: serde_json::to_vec_pretty(&json!({"models_path":provider.path,"models":models}))?,
        warnings,
    })
}

fn has_levels(model: &Value) -> bool {
    model["supported_reasoning_levels"]
        .as_array()
        .is_some_and(|levels| !levels.is_empty())
}

#[cfg(test)]
pub fn build<I>(model_ids: I) -> Result<ModelCatalog, Box<dyn Error>>
where
    I: IntoIterator<Item = String>,
{
    build_with_reasoning(model_ids, &[])
}

#[cfg(test)]
fn codex_catalog(
    saved: &[u8],
    cache: Option<&[u8]>,
    protocol: &str,
) -> Result<Vec<u8>, Box<dyn Error>> {
    codex_catalog_with_context(saved, cache, protocol, &CatalogPreferences::default())
}

pub(crate) fn codex_catalog_with_context(
    saved: &[u8],
    cache: Option<&[u8]>,
    protocol: &str,
    preferences: &CatalogPreferences,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let saved = serde_json::from_slice::<Catalog>(saved)?.models;
    // A partially written, optional CLI cache must not block a switch.
    let cache = cache
        .and_then(|bytes| serde_json::from_slice::<Catalog>(bytes).ok())
        .unwrap_or_default()
        .models;
    let mut ids = Vec::with_capacity(saved.len());
    let mut snapshots = BTreeMap::new();
    for row in &saved {
        let id = row["slug"].as_str().ok_or("模型目录缺少 slug")?.trim();
        ids.push(id.to_owned());
        snapshots.entry(id).or_insert(row);
    }
    let mut models = model_entries(ids, cache.iter().chain(&saved))?;
    for model in &mut models {
        let id = model["slug"].as_str().expect("model_info sets slug");
        let snapshot = snapshots[id];
        let source = cache
            .iter()
            .find(|m| m["slug"] == id)
            .unwrap_or(&Value::Null);
        let inputs = input_modalities(&snapshot["provider_input_modalities"])
            .or_else(|| input_modalities(&source["input_modalities"]))
            .or_else(|| input_modalities(&snapshot["published_input_modalities"]));
        if let Some(mut modes) = inputs {
            if protocol != "openai_responses" {
                modes.retain(|&tag| tag != "audio");
                if modes.is_empty() {
                    modes.push("text");
                }
            }
            model["input_modalities"] = json!(modes);
        }
        capabilities::apply(model, snapshot, source, protocol, preferences);
    }
    Ok(serde_json::to_vec_pretty(&json!({"models": models}))?)
}

#[cfg(test)]
pub fn build_with_reasoning<I>(
    model_ids: I,
    known_models: &[Value],
) -> Result<ModelCatalog, Box<dyn Error>>
where
    I: IntoIterator<Item = String>,
{
    let models = model_entries(model_ids, known_models)?;
    Ok(ModelCatalog {
        bytes: serde_json::to_vec_pretty(&json!({ "models": models }))?,
        warnings: Vec::new(),
    })
}

fn model_entries<'a>(
    model_ids: impl IntoIterator<Item = String>,
    known_models: impl IntoIterator<Item = &'a Value>,
) -> Result<Vec<Value>, Box<dyn Error>> {
    let mut seen = HashSet::new();
    let model_ids = model_ids
        .into_iter()
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
        .filter(|model| seen.insert(model.clone()))
        .collect::<Vec<_>>();
    if model_ids.is_empty() {
        return Err("模型列表中没有可用的模型 ID".into());
    }

    // Preserve source priority, but never let an empty cache entry hide published levels.
    let mut by_slug = BTreeMap::new();
    for known in known_models {
        if let Some(slug) = known["slug"].as_str() {
            let entry = by_slug.entry(slug).or_insert(known);
            if !has_levels(entry) && has_levels(known) {
                *entry = known;
            }
        }
    }
    let models = model_ids
        .iter()
        .map(|model| {
            let mut info = model_info(model);
            let defaults;
            let known = match by_slug.get(model.as_str()).copied() {
                Some(entry) => entry,
                None => {
                    defaults = reasoning(model, &DEFAULT_EFFORTS);
                    &defaults
                }
            };
            for field in [
                "supported_reasoning_levels",
                "default_reasoning_level",
                "supports_reasoning_summary_parameter",
                "default_reasoning_summary",
                "supports_reasoning_effort_updates",
            ] {
                if let Some(value) = known.get(field) {
                    info[field] = value.clone();
                }
            }
            info
        })
        .collect::<Vec<_>>();
    Ok(models)
}

// Codex persists `none` when the old picker had no choices. Only replace it
// when the new catalog explicitly rules it out and declares a usable default.
pub(crate) fn default_for_unsupported_none(
    path: &std::path::Path,
    slug: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    let catalog: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let models = catalog["models"].as_array().ok_or("模型目录缺少 models")?;
    let Some(model) = models.iter().find(|model| model["slug"] == slug) else {
        return Ok(None);
    };
    let (Some(levels), Some(default)) = (
        model["supported_reasoning_levels"].as_array(),
        model["default_reasoning_level"].as_str(),
    ) else {
        return Ok(None);
    };
    let supports = |effort: &str| levels.iter().any(|level| level["effort"] == effort);
    Ok((!supports("none") && supports(default)).then(|| default.to_owned()))
}

// Unspecified input capabilities retain Codex's text and image defaults.
fn model_info(model: &str) -> Value {
    json!({
        "slug": model,
        "display_name": model,
        "description": "Provider model",
        "base_instructions": "",
        "supported_reasoning_levels": [],
        "shell_type": "default",
        "visibility": "list",
        "supported_in_api": true,
        "priority": 0,
        "support_verbosity": false,
        "supports_reasoning_summary_parameter": false,
        "default_reasoning_summary": "none",
        "truncation_policy": { "mode": "bytes", "limit": 10000 },
        "experimental_supported_tools": []
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tiny_http::{Header, Response, Server};

    pub(super) fn fixture_models(ids: &[&str]) -> ProviderModels {
        ProviderModels {
            base: "https://example.invalid/v1".into(),
            path: "/v1/models",
            ids: ids.iter().map(|id| id.to_string()).collect(),
            limits: BTreeMap::new(),
            inputs: BTreeMap::new(),
            capabilities: BTreeMap::new(),
        }
    }

    fn assert_defaults(model: &Value) {
        let levels = model["supported_reasoning_levels"].as_array().unwrap();
        assert_eq!(
            levels
                .iter()
                .map(|v| v["effort"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(model["default_reasoning_level"], "medium");
    }

    #[test]
    fn registry_matches_endpoint_publisher_and_qualified_ids() {
        let data: Registry = serde_json::from_value(json!({
            "publisher":{"models":{
                "sample":{"canonical_model_id":"publisher/sample-v2", "reasoning_options":[{"type":"toggle"},{"type":"effort","values":["low","high","max"]}]},
                "fixed":{"reasoning_options":[{"type":"toggle"}]}
            }},
            "proxy":{"api":"https://proxy.example/v1", "models":{
                "sample":{"reasoning_options":[{"type":"effort","values":["high","max"]}]}
            }}
        })).unwrap();
        let ids = [
            "Sample",
            "publisher/sample",
            "publisher/sample-v2",
            "fixed",
            "sample-other",
        ]
        .map(String::from);
        let matched = registry_models(&data, "https://proxy.example", &ids);
        let catalog = build_with_reasoning(ids.clone(), &matched).unwrap();
        let data_out: Value = serde_json::from_slice(&catalog.bytes).unwrap();
        let models = &data_out["models"];
        assert_eq!(models[0]["slug"], "Sample");
        assert_eq!(models[0]["default_reasoning_level"], "high");
        assert_eq!(
            models[0]["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(models[1]["default_reasoning_level"], "low");
        assert_eq!(
            models[2]["supported_reasoning_levels"],
            models[1]["supported_reasoning_levels"]
        );
        assert_eq!(models[3]["supported_reasoning_levels"], json!([]));
        assert_defaults(&models[4]);
        assert_eq!(
            registry_models(&data, "https://other.example", &ids)[0]["default_reasoning_level"],
            "low"
        );
    }

    #[test]
    #[ignore = "requires the live OpenAI Codex and models.dev catalogs"]
    fn live_public_catalog_matches_exact_ids() {
        let client = crate::network::blocking_builder(MODELS_TIMEOUT)
            .unwrap()
            .build()
            .unwrap();
        let catalog = build_from_public_catalog(
            fixture_models(&[
                "gpt-6.3-astra",
                "gpt-6.3-astra-alias",
                "deepseek-v4-pro",
                "claude-haiku-4-5-20251001",
            ]),
            true,
            Vec::new(),
            || openai_models(&client),
            || registry(&client),
        )
        .unwrap();
        let data: Value = serde_json::from_slice(&catalog.bytes).unwrap();
        assert!(catalog.warnings.is_empty(), "{:?}", catalog.warnings);
        assert!(
            data["models"][3]["max_output_tokens"]
                .as_u64()
                .is_some_and(|n| n > 0)
        );
        let levels = data["models"][0]["supported_reasoning_levels"]
            .as_array()
            .unwrap();
        assert!(levels.iter().any(|level| level["effort"] == "max"));
        assert_defaults(&data["models"][1]);
        assert_eq!(data["models"][2]["default_reasoning_level"], "low");
    }

    #[test]
    fn registry_failure_keeps_metadata_without_restoring_removed_models() {
        let mut provider = fixture_models(&["known", "fresh", "known", "updated"]);
        provider.limits.insert("updated".into(), 12000);
        let catalog = build_from_public_catalog(provider, true, vec![
            json!({"slug":"removed", "max_output_tokens":999}),
            json!({"slug":"known", "max_output_tokens":8192, "default_reasoning_level":"high", "supported_reasoning_levels":[{"effort":"high"}]}),
            json!({"slug":"updated", "max_output_tokens":4096}),
        ], || panic!("no GPT ids"), || Err("fixture offline".into())).unwrap();
        assert_eq!(catalog.warnings.len(), 1);
        assert!(catalog.warnings[0].contains("fixture offline"));
        let saved: Catalog = serde_json::from_slice(&catalog.bytes).unwrap();
        assert_eq!(saved.models.len(), 3);
        assert_eq!(saved.models[0]["default_reasoning_level"], "high");
        assert_eq!(saved.models[1]["slug"], "fresh");
        assert_defaults(&saved.models[1]);
        assert_eq!(
            output_limits(&catalog.bytes).unwrap(),
            BTreeMap::from([("known".into(), 8192), ("updated".into(), 12000)])
        );
    }

    #[test]
    fn first_sync_works_with_both_public_catalogs_offline() {
        let catalog = build_from_public_catalog(
            fixture_models(&["gpt-custom", "private"]),
            false,
            vec![],
            || Err("offline".into()),
            || Err("offline".into()),
        )
        .unwrap();
        assert_eq!(catalog.warnings.len(), 2);
        let saved: Catalog = serde_json::from_slice(&catalog.bytes).unwrap();
        assert_eq!(saved.models.len(), 2);
        for model in &saved.models {
            assert_defaults(model);
        }
    }

    #[test]
    fn published_limits_do_not_cross_resellers_or_leak_into_codex_catalog() {
        let data: Registry = serde_json::from_value(json!({
            "other":{"api":"https://other.example","models":{"unlisted":{"limit":{"output":42}}}},
            "plan":{"api":"https://example.invalid/v1","models":{"sample":{"limit":{"output":65536}}}},
            "anthropic":{"models":{"sample":{"limit":{"output":64000}},"explicit":{"limit":{"output":64000}}}},
            "current":{"api":"https://example.invalid","models":{"sample":{"limit":{"output":32768}},"explicit":{"limit":{"output":1024}}}}
        })).unwrap();
        let mut provider = fixture_models(&["sample", "explicit", "anthropic/sample", "unlisted"]);
        provider.limits.insert("explicit".into(), 2048);
        let ids = provider.ids.clone();
        let catalog = build_from_public_catalog(
            provider,
            true,
            vec![],
            || unreachable!(),
            || Ok(Arc::new(data)),
        )
        .unwrap();
        assert_eq!(
            output_limits(&catalog.bytes).unwrap(),
            BTreeMap::from([
                ("sample".into(), 32768),
                ("explicit".into(), 2048),
                ("anthropic/sample".into(), 64000)
            ])
        );
        let saved: Catalog = serde_json::from_slice(&catalog.bytes).unwrap();
        let codex = build_with_reasoning(ids, &saved.models).unwrap();
        let visible: Value = serde_json::from_slice(&codex.bytes).unwrap();
        assert!(visible.get("models_path").is_none());
        assert!(output_limits(&codex.bytes).unwrap().is_empty());
    }

    #[test]
    fn codex_interaction_requires_exact_native_metadata() {
        let native = json!({
            "slug":"gpt-test",
            "base_instructions":"native",
            "model_messages":{"instructions_template":"ask", "collaboration_modes":{"default":"default"}},
            "experimental_supported_tools":["request_user_input_async","send_message_to_user_async","multi_agent_v2_in_code_mode","clock"]
        });
        let saved = json!({
            "slug":"gpt-test-alias",
            "base_instructions":"untrusted",
            "model_messages":{"instructions_template":"untrusted"},
            "experimental_supported_tools":["request_user_input_async"],
            "supported_reasoning_levels":[{"effort":"high"}]
        });
        let saved = json!({"models":[{"slug":"gpt-test","provider_input_modalities":["text","image","audio"]},saved]});
        let cache = json!({"models":[native.clone()]});
        let bytes = codex_catalog(
            &serde_json::to_vec(&saved).unwrap(),
            Some(&serde_json::to_vec(&cache).unwrap()),
            "openai_responses",
        )
        .unwrap();
        let data: Catalog = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            data.models[0]["input_modalities"],
            json!(["text", "image", "audio"])
        );
        let model = &data.models[0];
        assert_eq!(model["base_instructions"], "native");
        assert_eq!(model["model_messages"], native["model_messages"]);
        assert_eq!(
            model["experimental_supported_tools"],
            json!([
                "request_user_input_async",
                "send_message_to_user_async",
                "clock"
            ])
        );
        let alias = &data.models[1];
        assert_eq!(alias["base_instructions"], "");
        assert!(alias.get("model_messages").is_none());
        assert_eq!(alias["experimental_supported_tools"], json!([]));
        assert_eq!(alias["supported_reasoning_levels"][0]["effort"], "high");
    }

    #[test]
    fn input_sources_are_independent_of_reasoning_and_match_exact_ids() {
        let ids = ["gpt-a", "gpt-b", "gpt-c", "gpt-a-alias"];
        let saved = build_from_public_catalog(
            fixture_models(&ids), false, vec![],
            || Ok(vec![
                json!({"slug":"gpt-a","input_modalities":["text"],
                       "supported_reasoning_levels":[{"effort":"high"}],"default_reasoning_level":"high"}),
                json!({"slug":"gpt-b","input_modalities":["text","image","audio"]}),
                json!({"slug":"gpt-c","input_modalities":["text","image","audio"]}),
            ]),
            || Ok(Arc::new(Registry::new())),
        ).unwrap();
        let cache = br#"{"models":[
            {"slug":"gpt-a","input_modalities":["text","image","audio"]},
            {"slug":"gpt-b","input_modalities":[],"supported_reasoning_levels":[{"effort":"low"}],"default_reasoning_level":"low"},
            {"slug":"gpt-c","input_modalities":["text","image"]}
        ]}"#;
        let bytes = codex_catalog(&saved.bytes, Some(cache), "openai_responses").unwrap();
        let models = serde_json::from_slice::<Catalog>(&bytes).unwrap().models;
        assert_eq!(
            models[0]["input_modalities"],
            json!(["text", "image", "audio"])
        );
        assert_eq!(models[0]["default_reasoning_level"], "high");
        assert_eq!(
            models[1]["input_modalities"],
            json!(["text", "image", "audio"])
        );
        assert_eq!(models[1]["default_reasoning_level"], "low");
        assert_eq!(models[2]["input_modalities"], json!(["text", "image"]));
        assert!(models[3].get("input_modalities").is_none());
        assert!(
            models
                .iter()
                .all(|m| m.get("published_input_modalities").is_none())
        );

        let offline = build_from_public_catalog(
            fixture_models(&["gpt-b"]),
            false,
            serde_json::from_slice::<Catalog>(&saved.bytes)
                .unwrap()
                .models,
            || Err("offline".into()),
            || Err("offline".into()),
        )
        .unwrap();
        let bytes = codex_catalog(&offline.bytes, None, "openai_responses").unwrap();
        let models = serde_json::from_slice::<Catalog>(&bytes).unwrap().models;
        assert_eq!(models.len(), 1);
        assert_eq!(
            models[0]["input_modalities"],
            json!(["text", "image", "audio"])
        );
    }

    #[test]
    fn provider_declarations_override_cache_and_respect_protocol_conversion() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let task = thread::spawn(move || {
            server
                .recv()
                .unwrap()
                .respond(Response::from_string(
                    r#"{"data":[
                {"id":"restricted","input_modalities":["text"]},
                {"id":"multimodal","input_modalities":["text","image","audio","audio","video"]},
                {"id":"unknown","input_modalities":["video"]}
            ]}"#,
                ))
                .unwrap();
        });
        let saved = fetch(&url, "fixture").unwrap();
        task.join().unwrap();
        let cache = br#"{"models":[
            {"slug":"restricted","input_modalities":["text","image","audio"]},
            {"slug":"multimodal","input_modalities":["text"]}
        ]}"#;
        for protocol in ["openai_responses", "openai_chat", "anthropic_messages"] {
            let bytes = codex_catalog(&saved.bytes, Some(cache), protocol).unwrap();
            let models = serde_json::from_slice::<Catalog>(&bytes).unwrap().models;
            let expected = if protocol == "openai_responses" {
                json!(["text", "image", "audio"])
            } else {
                json!(["text", "image"])
            };
            assert_eq!(models[0]["input_modalities"], json!(["text"]));
            assert_eq!(models[1]["input_modalities"], expected);
            assert!(models[2].get("input_modalities").is_none());
            assert!(
                models
                    .iter()
                    .all(|m| m.get("provider_input_modalities").is_none())
            );
        }
    }

    #[test]
    fn empty_local_entry_does_not_hide_published_levels() {
        let models = [
            json!({"slug": "test-model", "supported_reasoning_levels": []}),
            json!({"slug": "test-model", "default_reasoning_level": "high",
                   "supported_reasoning_levels": [{"effort": "high", "description": "High"}]}),
        ];
        let catalog =
            build_with_reasoning(["test-model".into(), "test-model-alias".into()], &models)
                .unwrap();
        let data: Value = serde_json::from_slice(&catalog.bytes).unwrap();
        assert_eq!(data["models"][0]["default_reasoning_level"], "high");
        assert_eq!(
            data["models"][0]["supported_reasoning_levels"],
            models[1]["supported_reasoning_levels"]
        );
        assert_defaults(&data["models"][1]);
    }

    #[test]
    fn root_and_v1_urls_resolve_without_duplicate_segments() {
        assert_eq!(
            model_paths("https://api.example.com", None),
            ["/v1/models", "/models"]
        );
        assert_eq!(model_paths("https://api.example.com/v1", None), ["/models"]);
        assert_eq!(
            model_paths("https://api.example.com", Some("/models")),
            ["/models", "/v1/models"]
        );
        assert_eq!(
            model_paths("https://api.example.com", Some("https://other.invalid")),
            ["/v1/models", "/models"]
        );
    }

    #[test]
    fn catalog_preserves_order_and_removes_duplicate_ids() {
        let catalog = build([
            "model-b".to_string(),
            " model-a ".to_string(),
            "model-b".to_string(),
        ])
        .expect("build catalog");
        let value: Value = serde_json::from_slice(&catalog.bytes).expect("parse catalog");
        let ids = value["models"]
            .as_array()
            .expect("models array")
            .iter()
            .map(|model| model["slug"].as_str().expect("slug"))
            .collect::<Vec<_>>();
        assert_eq!(ids, ["model-b", "model-a"]);
        for model in value["models"].as_array().unwrap() {
            assert!(model.get("input_modalities").is_none());
            assert_eq!(model["visibility"], "list");
            assert_eq!(model["supported_in_api"], true);
            assert!(model.get("context_window").is_none());
            assert_defaults(model);
        }
    }

    #[test]
    fn fetches_standard_models_with_bearer_auth() {
        let server = Server::http("127.0.0.1:0").expect("bind server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            let mut request = server.recv().expect("receive request");
            assert_eq!(request.method().as_str(), "GET");
            assert_eq!(request.url(), "/v1/models");
            let authorization = request
                .headers()
                .iter()
                .find(|header| header.field.equiv("Authorization"))
                .expect("authorization");
            assert_eq!(authorization.value.as_str(), "Bearer fixture-key");
            let mut body = String::new();
            request
                .as_reader()
                .read_to_string(&mut body)
                .expect("read request");
            assert!(body.is_empty());
            request
                .respond(
                    Response::from_string(r#"{"data":[{"id":"model-a"},{"id":"model-b"}]}"#)
                        .with_header(
                            Header::from_bytes("Content-Type", "application/json")
                                .expect("content type"),
                        ),
                )
                .expect("respond");
        });

        let catalog = fetch(&format!("http://{address}"), "fixture-key").expect("fetch catalog");
        let value: Value = serde_json::from_slice(&catalog.bytes).expect("parse catalog");
        let ids = value["models"]
            .as_array()
            .expect("models array")
            .iter()
            .map(|model| model["slug"].as_str().expect("slug"))
            .collect::<Vec<_>>();
        assert_eq!(ids, ["model-a", "model-b"]);
        handle.join().expect("join server");
    }
}

#[cfg(test)]
mod pagination_regression_tests {
    use super::*;
    use tiny_http::{Response, Server};
    #[test]
    fn reads_all_pages_without_duplicate_models() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let task = std::thread::spawn(move || {
            let first = server.recv().unwrap();
            assert_eq!(first.url(), "/v1/models");
            first
                .respond(Response::from_string(
                    r#"{"data":[{"id":"first"}],"has_more":true,"last_id":"first"}"#,
                ))
                .unwrap();
            let second = server.recv().unwrap();
            assert!(second.url().contains("after_id=first"));
            second
                .respond(Response::from_string(
                    r#"{"data":[{"id":"first"},{"id":"second"}],"has_more":false}"#,
                ))
                .unwrap();
        });
        let catalog = fetch(&url, "fixture").unwrap();
        let data: Value = serde_json::from_slice(&catalog.bytes).unwrap();
        assert_eq!(data["models"].as_array().unwrap().len(), 2);
        task.join().unwrap();
    }
}
