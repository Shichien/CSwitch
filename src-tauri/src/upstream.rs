use reqwest::blocking::Client;
use reqwest::header::CONTENT_TYPE;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::error::Error;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const BASELINE_PROBE_PATH: &str = "__cswitch_probe__";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detection {
    pub protocol: String,
    pub inference_endpoint: String,
    pub anthropic_auth: bool,
    pub routing_required: bool,
    pub message: String,
}

enum ProbeOutcome {
    Confirmed,
    Exists,
    Missing,
    Auth(String),
    Inconclusive(String),
}

#[derive(Clone)]
struct Baseline {
    status: u16,
    content_type: String,
    body: String,
}

impl Baseline {
    fn matches(&self, status: u16, content_type: &str, body: &str) -> bool {
        self.status == status
            && response_signature(&self.content_type, &self.body)
                == response_signature(content_type, body)
    }
}

struct Prober<'a> {
    client: &'a Client,
    api_key: &'a str,
    baselines: HashMap<String, Baseline>,
}

pub fn detect(api_url: &str, api_key: &str) -> Result<Detection, Box<dyn Error>> {
    detect_inner(api_url, api_key, None)
}

pub fn detect_protocol(
    api_url: &str,
    api_key: &str,
    protocol: &str,
) -> Result<Detection, Box<dyn Error>> {
    detect_inner(api_url, api_key, Some(protocol))
}

fn detect_inner(
    api_url: &str,
    api_key: &str,
    forced_protocol: Option<&str>,
) -> Result<Detection, Box<dyn Error>> {
    let client = crate::network::blocking_builder(PROBE_TIMEOUT)?
        .user_agent(concat!("CSwitch/", env!("CARGO_PKG_VERSION")))
        .build()?;

    let protocols: Vec<(&str, &str, bool)> = match forced_protocol {
        Some(protocol) => {
            vec![protocol_spec(protocol).ok_or_else(|| format!("不支持的上游协议：{protocol}"))?]
        }
        None => vec![
            ("responses", "openai_responses", false),
            ("chat", "openai_chat", false),
            ("anthropic", "anthropic_messages", true),
        ],
    };

    let mut prober = Prober {
        client: &client,
        api_key,
        baselines: HashMap::new(),
    };
    let mut errors = Vec::new();
    for (probe, protocol, anthropic) in &protocols {
        let mut endpoint_hit = None;
        for endpoint in endpoint_candidates(api_url, probe) {
            match prober.probe(&endpoint, probe, *anthropic) {
                ProbeOutcome::Confirmed | ProbeOutcome::Exists => {
                    endpoint_hit = Some(endpoint);
                    break;
                }
                ProbeOutcome::Missing => {}
                ProbeOutcome::Auth(error) | ProbeOutcome::Inconclusive(error) => errors.push(error),
            }
        }
        if let Some(endpoint) = endpoint_hit {
            return Ok(detection_for(protocol, endpoint, *anthropic));
        }
    }

    if forced_protocol.is_some()
        && let Some((probe, protocol, anthropic)) = protocols.first()
        && let Some(endpoint) =
            resolve_endpoint_by_models(&client, api_url, api_key, probe, *anthropic)
    {
        return Ok(detection_for(protocol, endpoint, *anthropic));
    }

    let mut message = String::from("尚未确认可用的推理接口。");
    if !errors.is_empty() {
        message.push_str(&errors.join("；"));
        message.push('。');
    }
    message.push_str("如果该上游不响应空请求探测，请手动选择协议后重试。");
    Err(message.into())
}

fn detection_for(protocol: &str, endpoint: String, anthropic_auth: bool) -> Detection {
    Detection {
        protocol: protocol.into(),
        inference_endpoint: endpoint,
        anthropic_auth,
        routing_required: protocol != "openai_responses",
        message: if protocol == "openai_responses" {
            "上游提供 Responses，使用直连模式".into()
        } else {
            format!(
                "上游提供 {}，需要启用本地协议转换",
                protocol_label(protocol)
            )
        },
    }
}

fn protocol_spec(protocol: &str) -> Option<(&'static str, &'static str, bool)> {
    match protocol {
        "openai_responses" => Some(("responses", "openai_responses", false)),
        "openai_chat" => Some(("chat", "openai_chat", false)),
        "anthropic_messages" => Some(("anthropic", "anthropic_messages", true)),
        _ => None,
    }
}

pub fn protocol_label(protocol: &str) -> &'static str {
    match protocol {
        "openai_responses" => "Responses",
        "openai_chat" => "OpenAI Chat Completions",
        "anthropic_messages" => "Anthropic Messages",
        _ => "未知协议",
    }
}

pub fn base_url_for_endpoint(endpoint: &str, protocol: &str) -> Result<String, Box<dyn Error>> {
    let suffix = match protocol {
        "openai_responses" => "/responses",
        "openai_chat" => "/chat/completions",
        "anthropic_messages" => "/messages",
        _ => return Err(format!("不支持的上游协议：{protocol}").into()),
    };
    endpoint
        .strip_suffix(suffix)
        .map(|base| base.trim_end_matches('/').to_string())
        .filter(|base| !base.is_empty())
        .ok_or_else(|| format!("推理接口地址与协议不匹配：{endpoint}").into())
}

impl Prober<'_> {
    fn probe(&mut self, endpoint: &str, probe: &str, anthropic_auth: bool) -> ProbeOutcome {
        let request = self.client.post(endpoint).json(&json!({}));
        let response = if anthropic_auth {
            request
                .header("x-api-key", self.api_key)
                .header("anthropic-version", "2023-06-01")
                .send()
        } else {
            request.bearer_auth(self.api_key).send()
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                return ProbeOutcome::Inconclusive(format!("{endpoint}：{}", error.without_url()));
            }
        };
        let status = response.status();
        let code = status.as_u16();
        if matches!(code, 404 | 405 | 410) {
            return ProbeOutcome::Missing;
        }
        if matches!(code, 401 | 403) {
            return ProbeOutcome::Auth(format!("{endpoint}：认证返回 {status}"));
        }
        if status.is_server_error() || matches!(code, 408 | 429) || status.is_redirection() {
            return ProbeOutcome::Inconclusive(format!("{endpoint}：探测返回 {status}"));
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let text = match response.text() {
            Ok(text) => text,
            Err(_) => {
                return ProbeOutcome::Inconclusive(format!("{endpoint}：读取响应失败"));
            }
        };
        let body = serde_json::from_str::<Value>(&text).ok();

        if status.is_success() {
            if let Some(body) = body.as_ref()
                && protocol_response(probe, body)
            {
                return ProbeOutcome::Confirmed;
            }
            let baseline = self.baseline(&endpoint_prefix(endpoint, probe));
            if baseline.matches(code, &content_type, &text) {
                return ProbeOutcome::Inconclusive(format!(
                    "{endpoint}：{status} 响应是网站页面或其他非接口内容"
                ));
            }
            return ProbeOutcome::Exists;
        }

        if matches!(code, 400 | 422) && body.as_ref().is_some_and(is_model_required_error) {
            return ProbeOutcome::Confirmed;
        }

        if status.is_client_error() {
            let baseline = self.baseline(&endpoint_prefix(endpoint, probe));
            if baseline.matches(code, &content_type, &text) {
                return ProbeOutcome::Inconclusive(format!(
                    "{endpoint}：{status} 响应没有提供可识别的协议结构"
                ));
            }
            return ProbeOutcome::Exists;
        }

        ProbeOutcome::Inconclusive(format!("{endpoint}：{status} 响应没有提供可识别的协议结构"))
    }

    fn baseline(&mut self, prefix: &str) -> Baseline {
        if let Some(baseline) = self.baselines.get(prefix) {
            return baseline.clone();
        }
        let url = format!("{prefix}/{BASELINE_PROBE_PATH}");
        let baseline = match self
            .client
            .post(&url)
            .bearer_auth(self.api_key)
            .json(&json!({}))
            .send()
        {
            Ok(response) => {
                let status = response.status().as_u16();
                let content_type = response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = response.text().unwrap_or_default();
                Baseline {
                    status,
                    content_type,
                    body,
                }
            }
            Err(_) => Baseline {
                status: 0,
                content_type: String::new(),
                body: String::new(),
            },
        };
        self.baselines.insert(prefix.to_string(), baseline.clone());
        baseline
    }
}

fn protocol_response(probe: &str, body: &Value) -> bool {
    match probe {
        "responses" => body["object"] == "response",
        "chat" => body["object"] == "chat.completion",
        "anthropic" => body["type"] == "message",
        _ => false,
    }
}

fn is_model_required_error(body: &Value) -> bool {
    let error = &body["error"];
    let message = error["message"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    error["param"] == "model"
        || message.ends_with("model must be a nonempty string")
        || message.ends_with("model must be a non-empty string")
        || (message.contains("model")
            && (message.contains("required") || message.contains("missing")))
}

fn response_signature(content_type: &str, body: &str) -> String {
    if content_type.to_ascii_lowercase().contains("html") || body.trim_start().starts_with('<') {
        return "html".into();
    }
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        let code = value
            .get("code")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/error/code").and_then(Value::as_str))
            .or_else(|| value.pointer("/error/type").and_then(Value::as_str))
            .unwrap_or("");
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| value.get("message").and_then(Value::as_str))
            .unwrap_or("")
            .to_ascii_lowercase();
        return format!(
            "json:{code}:{}",
            message.chars().take(120).collect::<String>()
        );
    }
    format!("text:{}", body.trim())
}

fn endpoint_prefix(endpoint: &str, probe: &str) -> String {
    let suffix = match probe {
        "responses" => "/responses",
        "chat" => "/chat/completions",
        "anthropic" => "/messages",
        _ => return endpoint.to_string(),
    };
    endpoint
        .strip_suffix(suffix)
        .unwrap_or(endpoint)
        .to_string()
}

fn resolve_endpoint_by_models(
    client: &Client,
    api_url: &str,
    api_key: &str,
    probe: &str,
    anthropic_auth: bool,
) -> Option<String> {
    for endpoint in endpoint_candidates(api_url, probe) {
        let prefix = endpoint_prefix(&endpoint, probe);
        let url = format!("{prefix}/models");
        let request = client.get(&url);
        let response = if anthropic_auth {
            request
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01")
                .send()
        } else {
            request.bearer_auth(api_key).send()
        };
        let Ok(response) = response else { continue };
        if !response.status().is_success() {
            continue;
        }
        let Ok(body) = response.json::<Value>() else {
            continue;
        };
        let has_models = body
            .get("data")
            .or_else(|| body.get("models"))
            .is_some_and(Value::is_array);
        if has_models {
            return Some(endpoint);
        }
    }
    None
}

fn endpoint_candidates(api_url: &str, protocol: &str) -> Vec<String> {
    let base = crate::config::api_base(api_url);
    let suffix = match protocol {
        "responses" => "responses",
        "chat" => "chat/completions",
        "anthropic" => "messages",
        _ => return Vec::new(),
    };
    let mut candidates = Vec::new();
    if base.ends_with("/v1") {
        candidates.push(format!("{base}/{suffix}"));
    } else {
        candidates.push(format!("{base}/v1/{suffix}"));
        candidates.push(format!("{base}/{suffix}"));
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tiny_http::{Response, Server, StatusCode};

    #[test]
    fn candidates_cover_root_and_v1_without_duplicate_v1() {
        assert_eq!(
            endpoint_candidates("https://api.example.com", "responses"),
            [
                "https://api.example.com/v1/responses",
                "https://api.example.com/responses"
            ]
        );
        assert_eq!(
            endpoint_candidates("https://api.example.com/v1", "chat"),
            ["https://api.example.com/v1/chat/completions"]
        );
    }

    #[test]
    fn collapses_only_trailing_version_segments() {
        let url =
            crate::config::normalize_api_url(" https://example.com/v1/team/v1/v1/v1/ ").unwrap();
        assert_eq!(url, "https://example.com/v1/team/v1");
        assert_eq!(crate::config::api_base("https://v1/v1"), "https://v1/v1");
        assert_eq!(
            endpoint_candidates("https://example.com/v1/v1/", "responses"),
            ["https://example.com/v1/responses"]
        );
    }

    #[test]
    fn recognizes_nonempty_model_error_on_first_versioned_request() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr());
        let handle = thread::spawn(move || {
            let request = server.recv().unwrap();
            assert_eq!(request.url(), "/v1/responses");
            request.respond(Response::from_string(r#"{"error":{"param":null,"message":"invalid request: model must be a nonempty string","type":"invalid_request_error"}}"#).with_status_code(StatusCode(400))).unwrap();
        });
        let result = detect(&base, "fixture").unwrap();
        assert_eq!(result.inference_endpoint, format!("{base}/v1/responses"));
        assert!(!result.routing_required);
        handle.join().unwrap();
    }

    #[test]
    fn detects_responses_without_trying_other_protocols() {
        let server = Server::http("127.0.0.1:0").expect("server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            let request = server.recv().expect("request");
            assert!(request.url().ends_with("/responses"));
            request
                .respond(Response::from_string(r#"{"error":{"message":"Missing required parameter: model","param":"model"}}"#).with_status_code(StatusCode(400)))
                .expect("respond responses probe");
        });

        let result = detect(&format!("http://{address}"), "key").expect("detect");
        assert_eq!(result.protocol, "openai_responses");
        assert!(!result.routing_required);
        handle.join().expect("join");
    }

    #[test]
    fn detects_chat_when_responses_is_missing() {
        let server = Server::http("127.0.0.1:0").expect("server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            for _ in 0..3 {
                let request = server.recv().expect("request");
                let status = if request.url().ends_with("/responses") {
                    StatusCode(404)
                } else {
                    StatusCode(400)
                };
                request.respond(Response::from_string(r#"{"error":{"message":"Missing required parameter: model","param":"model"}}"#).with_status_code(status)).expect("response");
            }
        });
        let result = detect(&format!("http://{address}"), "key").expect("detect");
        assert_eq!(result.protocol, "openai_chat");
        assert!(result.routing_required);
        handle.join().expect("join");
    }

    #[test]
    fn detects_anthropic_after_openai_protocols_are_missing() {
        let server = Server::http("127.0.0.1:0").expect("server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            for _ in 0..5 {
                let request = server.recv().expect("request");
                if request.url().ends_with("/messages") {
                    assert!(
                        request
                            .headers()
                            .iter()
                            .any(|header| header.field.equiv("x-api-key")
                                && header.value.as_str() == "key")
                    );
                    assert!(
                        request
                            .headers()
                            .iter()
                            .any(|header| header.field.equiv("anthropic-version"))
                    );
                    request
                        .respond(Response::from_string(r#"{"error":{"message":"Missing required parameter: model","param":"model"}}"#).with_status_code(StatusCode(400)))
                        .expect("respond messages probe");
                } else {
                    request
                        .respond(Response::empty(StatusCode(404)))
                        .expect("respond missing OpenAI endpoint");
                }
            }
        });

        let result = detect(&format!("http://{address}"), "key").expect("detect");
        assert_eq!(result.protocol, "anthropic_messages");
        assert!(result.routing_required);
        assert!(result.anthropic_auth);
        handle.join().expect("join");
    }

    #[test]
    fn generic_rejection_on_existing_route_is_detected() {
        let server = Server::http("127.0.0.1:0").expect("server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let request = server.recv().expect("request");
                if request.url().ends_with(BASELINE_PROBE_PATH) {
                    request
                        .respond(
                            Response::from_string("404 page not found")
                                .with_status_code(StatusCode(404)),
                        )
                        .expect("respond baseline");
                } else {
                    assert!(request.url().ends_with("/v1/responses"));
                    request
                        .respond(
                            Response::from_string(
                                r#"{"code":"INVALID_REQUEST","message":"请求参数错误"}"#,
                            )
                            .with_status_code(StatusCode(400)),
                        )
                        .expect("respond generic rejection");
                }
            }
        });

        let result = detect(&format!("http://{address}"), "key").expect("detect");
        assert_eq!(result.protocol, "openai_responses");
        assert_eq!(
            result.inference_endpoint,
            format!("http://{address}/v1/responses")
        );
        handle.join().expect("join");
    }

    #[test]
    fn spa_html_fallback_is_not_treated_as_protocol_support() {
        let server = Server::http("127.0.0.1:0").expect("server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            for _ in 0..8 {
                let request = server.recv().expect("request");
                request
                    .respond(
                        Response::from_string("<!doctype html><html></html>").with_header(
                            tiny_http::Header::from_bytes(
                                "Content-Type",
                                "text/html; charset=utf-8",
                            )
                            .expect("content type"),
                        ),
                    )
                    .expect("respond spa page");
            }
        });

        assert!(detect(&format!("http://{address}"), "key").is_err());
        handle.join().expect("join");
    }

    #[test]
    fn html_fallback_on_unknown_path_does_not_hide_real_v1_endpoint() {
        let server = Server::http("127.0.0.1:0").expect("server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            for _ in 0..7 {
                let request = server.recv().expect("request");
                if request.url() == "/v1/messages" {
                    request
                        .respond(
                            Response::from_string(
                                r#"{"type":"error","error":{"message":"model is required"}}"#,
                            )
                            .with_status_code(StatusCode(400)),
                        )
                        .expect("respond messages");
                } else {
                    request
                        .respond(
                            Response::from_string("<!doctype html><html></html>").with_header(
                                tiny_http::Header::from_bytes("Content-Type", "text/html")
                                    .expect("content type"),
                            ),
                        )
                        .expect("respond spa fallback");
                }
            }
        });

        let result = detect(&format!("http://{address}"), "key").expect("detect");
        assert_eq!(result.protocol, "anthropic_messages");
        assert_eq!(
            result.inference_endpoint,
            format!("http://{address}/v1/messages")
        );
        assert!(result.anthropic_auth);
        handle.join().expect("join");
    }

    #[test]
    fn masked_gateway_error_is_not_treated_as_route_evidence() {
        let server = Server::http("127.0.0.1:0").expect("server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            for _ in 0..8 {
                let request = server.recv().expect("request");
                request
                    .respond(
                        Response::from_string(r#"{"error":"bad request"}"#)
                            .with_status_code(StatusCode(400)),
                    )
                    .expect("respond masked error");
            }
        });

        assert!(detect(&format!("http://{address}"), "key").is_err());
        handle.join().expect("join");
    }

    #[test]
    fn forced_protocol_falls_back_to_models_endpoint_when_probes_are_rejected() {
        let server = Server::http("127.0.0.1:0").expect("server");
        let address = server.server_addr();
        let handle = thread::spawn(move || {
            for _ in 0..3 {
                let request = server.recv().expect("request");
                if request.method() == &tiny_http::Method::Get {
                    if request.url() == "/v1/models" {
                        request
                            .respond(Response::from_string(r#"{"data":[{"id":"m"}]}"#))
                            .expect("respond models");
                    } else {
                        request
                            .respond(Response::empty(StatusCode(404)))
                            .expect("respond missing models");
                    }
                } else {
                    request
                        .respond(Response::empty(StatusCode(403)))
                        .expect("respond blocked probe");
                }
            }
        });

        let result = detect_protocol(&format!("http://{address}"), "key", "openai_chat")
            .expect("forced detect");
        assert_eq!(result.protocol, "openai_chat");
        assert_eq!(
            result.inference_endpoint,
            format!("http://{address}/v1/chat/completions")
        );
        assert!(result.routing_required);
        handle.join().expect("join");
    }

    #[test]
    fn rejects_unknown_protocol_without_network_access() {
        assert!(detect_protocol("http://127.0.0.1:9", "key", "unknown").is_err());
    }

    #[test]
    fn derives_the_codex_base_url_from_the_detected_endpoint() {
        assert_eq!(
            base_url_for_endpoint("https://api.example.com/v1/responses", "openai_responses")
                .unwrap(),
            "https://api.example.com/v1"
        );
        assert_eq!(
            base_url_for_endpoint("https://api.example.com/chat/completions", "openai_chat")
                .unwrap(),
            "https://api.example.com"
        );
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use tiny_http::{Response, Server, StatusCode};
    #[test]
    fn server_error_is_not_protocol_support() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", server.server_addr());
        let thread = std::thread::spawn(move || {
            for _ in 0..6 {
                server
                    .recv()
                    .unwrap()
                    .respond(Response::empty(StatusCode(500)))
                    .unwrap();
            }
        });
        assert!(detect(&endpoint, "fixture").is_err());
        thread.join().unwrap();
    }
}
