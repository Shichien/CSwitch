use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;

const MODELS_TIMEOUT: Duration = Duration::from_secs(20);
#[derive(Debug)]
pub struct ModelCatalog {
    pub bytes: Vec<u8>,
}

#[cfg(test)]
pub fn fetch(api_url: &str, api_key: &str) -> Result<ModelCatalog, Box<dyn Error>> {
    fetch_with_auth(api_url, api_key, false)
}

pub fn fetch_with_auth(
    api_url: &str,
    api_key: &str,
    anthropic_auth: bool,
) -> Result<ModelCatalog, Box<dyn Error>> {
    let client = crate::network::blocking_builder(MODELS_TIMEOUT)?
        .user_agent(concat!("CSwitch/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let base = crate::config::api_base(api_url);
    let endpoints = if base.ends_with("/v1") {
        vec![format!("{base}/models")]
    } else {
        vec![format!("{base}/v1/models"), format!("{base}/models")]
    };
    for endpoint in endpoints {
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
            if response.status().as_u16() == 404 && after.is_none() {
                break;
            }
            if !response.status().is_success() {
                return Err(
                    format!("模型列表请求失败 {endpoint}，返回 {}", response.status()).into(),
                );
            }
            let payload: Value = response.json().map_err(|_| "模型列表返回了非 JSON 内容")?;
            let list = payload
                .get("data")
                .or_else(|| payload.get("models"))
                .and_then(Value::as_array)
                .ok_or("模型列表缺少 data 或 models 数组")?;
            for model in list {
                let id = model
                    .as_str()
                    .or_else(|| model.get("id").and_then(Value::as_str))
                    .or_else(|| model.get("slug").and_then(Value::as_str))
                    .ok_or("模型列表条目缺少模型编号")?;
                models.push(id.to_string());
            }
            if payload["has_more"] != true {
                return build_from_public_catalog(models, &client, base, public_registry);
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

const DEFAULT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

#[derive(serde::Deserialize)]
struct Provider {
    api: Option<String>,
    models: BTreeMap<String, Model>,
}

#[derive(serde::Deserialize)]
struct Model {
    canonical_model_id: Option<String>,
    #[serde(default)]
    reasoning_options: Vec<ReasoningOption>,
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
    let data = Arc::new(
        client
            .get("https://models.dev/api.json")
            .send()
            .and_then(|response| response.error_for_status())
            .and_then(|response| response.json::<Registry>())
            .map_err(|e| format!("读取 models.dev 模型库失败：{e}"))?,
    );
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

fn registry_models(registry: &Registry, base: &str, ids: &[String]) -> Vec<Value> {
    let endpoint = |url: &str| {
        url.trim_end_matches('/')
            .trim_end_matches("/v1")
            .to_ascii_lowercase()
    };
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

fn build_from_public_catalog(
    ids: Vec<String>,
    client: &reqwest::blocking::Client,
    base: &str,
    load_registry: impl FnOnce(&reqwest::blocking::Client) -> Result<Arc<Registry>, Box<dyn Error>>,
) -> Result<ModelCatalog, Box<dyn Error>> {
    let mut known = Vec::new();
    if ids.iter().any(|id| id.trim().starts_with("gpt-")) {
        #[derive(serde::Deserialize)]
        struct Catalog {
            models: Vec<Value>,
        }
        // The provider key is attached only to the provider request, never to the client.
        let url = "https://raw.githubusercontent.com/openai/codex/main/codex-rs/models-manager/models.json";
        let catalog = client
            .get(url)
            .timeout(Duration::from_secs(8))
            .send()
            .and_then(|response| response.error_for_status())
            .and_then(|response| response.json::<Catalog>())
            .map_err(|e| format!("读取 OpenAI 官方模型目录失败：{e}"))?;
        known = catalog.models;
    }
    let missing = ids
        .iter()
        .filter(|id| {
            !known
                .iter()
                .any(|m| m["slug"] == id.trim() && has_levels(m))
        })
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        known.extend(registry_models(
            load_registry(client)?.as_ref(),
            base,
            &missing,
        ));
    }
    build_with_reasoning(ids, &known)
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

pub fn build_with_reasoning<I>(
    model_ids: I,
    known_models: &[Value],
) -> Result<ModelCatalog, Box<dyn Error>>
where
    I: IntoIterator<Item = String>,
{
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
    Ok(ModelCatalog {
        bytes: serde_json::to_vec_pretty(&json!({ "models": models }))?,
    })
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

#[cfg(test)]
fn models_endpoint(api_url: &str) -> String {
    let base = crate::config::api_base(api_url);
    if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    }
}

// Generic model IDs do not establish input capabilities. Leave input_modalities
// unspecified so Codex uses its backward-compatible text + image default.
// In particular, never synthesize a text-only restriction for every provider.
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
            vec![
                "gpt-6.3-astra".into(),
                "gpt-6.3-astra-alias".into(),
                "deepseek-v4-pro".into(),
            ],
            &client,
            "https://example.invalid",
            registry,
        )
        .unwrap();
        let data: Value = serde_json::from_slice(&catalog.bytes).unwrap();
        let levels = data["models"][0]["supported_reasoning_levels"]
            .as_array()
            .unwrap();
        assert!(levels.iter().any(|level| level["effort"] == "max"));
        assert_defaults(&data["models"][1]);
        assert_eq!(data["models"][2]["default_reasoning_level"], "low");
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
            models_endpoint("https://api.example.com"),
            "https://api.example.com/v1/models"
        );
        assert_eq!(
            models_endpoint("https://api.example.com/v1"),
            "https://api.example.com/v1/models"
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
        let catalog = fetch_with_auth(&url, "fixture", false).unwrap();
        let data: Value = serde_json::from_slice(&catalog.bytes).unwrap();
        assert_eq!(data["models"].as_array().unwrap().len(), 2);
        task.join().unwrap();
    }
}
