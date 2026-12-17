use serde_json::{Value, json};
use std::collections::HashSet;
use std::error::Error;
use std::time::Duration;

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
                return build_from_public_catalog(models, &client);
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

fn build_from_public_catalog(
    ids: Vec<String>,
    client: &reqwest::blocking::Client,
) -> Result<ModelCatalog, Box<dyn Error>> {
    if !ids.iter().any(|id| id.trim().starts_with("gpt-")) {
        return build(ids);
    }
    #[derive(serde::Deserialize)]
    struct Catalog {
        models: Vec<Value>,
    }
    // The provider key is attached only to the provider request, never to the client.
    let url =
        "https://raw.githubusercontent.com/openai/codex/main/codex-rs/models-manager/models.json";
    let catalog = client
        .get(url)
        .timeout(Duration::from_secs(8))
        .send()
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.json::<Catalog>())
        .map_err(|e| format!("读取 OpenAI 官方模型目录失败：{e}"))?;
    build_with_reasoning(ids, &catalog.models)
}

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

    let models = model_ids
        .iter()
        .map(|model| {
            let mut info = model_info(model);
            // An ID-only cache entry must not hide a later exact match with usable levels.
            if let Some(known) = known_models.iter().find(|known| {
                known["slug"] == *model
                    && known["supported_reasoning_levels"]
                        .as_array()
                        .is_some_and(|levels| !levels.is_empty())
            }) {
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

    #[test]
    #[ignore = "requires the live OpenAI Codex catalog"]
    fn live_public_catalog_matches_exact_ids() {
        let client = crate::network::blocking_builder(MODELS_TIMEOUT)
            .unwrap()
            .build()
            .unwrap();
        let catalog = build_from_public_catalog(
            vec!["gpt-6.3-astra".into(), "gpt-6.3-astra-alias".into()],
            &client,
        )
        .unwrap();
        let data: Value = serde_json::from_slice(&catalog.bytes).unwrap();
        let levels = data["models"][0]["supported_reasoning_levels"]
            .as_array()
            .unwrap();
        assert!(levels.iter().any(|level| level["effort"] == "max"));
        assert_eq!(data["models"][1]["supported_reasoning_levels"], json!([]));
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
        assert_eq!(data["models"][1]["supported_reasoning_levels"], json!([]));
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
            assert_eq!(model["supported_reasoning_levels"], json!([]));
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
