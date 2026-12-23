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
    #[serde(skip)]
    pub models: Option<crate::model_catalog::ProviderModels>,
}

enum ProbeReply {
    Unrelated,
    Success(Value),
    Rejected(u16, Option<Value>),
}

impl ProbeReply {
    fn confirms(&self, protocol: &str) -> bool {
        match self {
            Self::Success(body) => match protocol {
                "openai_responses" => body["object"] == "response",
                "openai_chat" => body["object"] == "chat.completion",
                "anthropic_messages" => body["type"] == "message",
                _ => false,
            },
            Self::Rejected(400 | 422, Some(body)) => is_parameter_error(protocol, body),
            _ => false,
        }
    }

    // Gateways often echo the requested path or a request ID in otherwise identical errors.
    fn rejection_signature(&self) -> Option<(u16, Option<&Value>, Option<&Value>)> {
        let Self::Rejected(status, body) = self else {
            return None;
        };
        let code = body
            .as_ref()
            .and_then(|b| b.get("code").or_else(|| b.pointer("/error/code")));
        let kind = body.as_ref().and_then(|b| b.pointer("/error/type"));
        Some((*status, code, kind))
    }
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

    let protocols: &[&str] = match &forced_protocol {
        Some(protocol) => std::slice::from_ref(protocol),
        None => &["openai_responses", "openai_chat", "anthropic_messages"],
    };
    let mut errors = Vec::new();
    let mut rejected = Vec::new();
    for &protocol in protocols {
        let (suffix, anthropic) = protocol_spec(protocol)?;
        for endpoint in endpoint_candidates(api_url, suffix) {
            match probe(&client, &endpoint, api_key, anthropic) {
                Ok(reply) if reply.confirms(protocol) => {
                    return Ok(detection_for(protocol, endpoint, anthropic));
                }
                Ok(reply @ ProbeReply::Rejected(..)) => {
                    rejected.push((protocol, endpoint, anthropic, reply));
                }
                Ok(_) => {}
                Err(error) => errors.push(error),
            }
        }
    }

    // Only compare generic rejections if no endpoint gave an explicit protocol response.
    let mut baselines = HashMap::new();
    for (protocol, endpoint, anthropic, reply) in rejected {
        let base = base_url_for_endpoint(&endpoint, protocol)?;
        let baseline = baselines
            .entry((base, anthropic))
            .or_insert_with_key(|(base, auth)| {
                let url = format!("{base}/{BASELINE_PROBE_PATH}");
                match probe(&client, &url, api_key, *auth) {
                    Ok(reply) => Some(reply),
                    Err(error) => {
                        errors.push(error);
                        None
                    }
                }
            });
        if let Some(other) = baseline
            && other.rejection_signature() != reply.rejection_signature()
        {
            return Ok(detection_for(protocol, endpoint, anthropic));
        }
    }

    if let Some(protocol) = forced_protocol {
        let (suffix, anthropic) = protocol_spec(protocol)?;
        let models = crate::model_catalog::fetch_provider_models(
            &client, api_url, api_key, anthropic, None,
        )?;
        let endpoint = format!("{}{suffix}", models.base);
        let mut detection = detection_for(protocol, endpoint, anthropic);
        detection.models = Some(models);
        return Ok(detection);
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
        models: None,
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

fn protocol_spec(protocol: &str) -> Result<(&'static str, bool), Box<dyn Error>> {
    match protocol {
        "openai_responses" => Ok(("/responses", false)),
        "openai_chat" => Ok(("/chat/completions", false)),
        "anthropic_messages" => Ok(("/messages", true)),
        _ => Err(format!("不支持的上游协议：{protocol}").into()),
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
    let (suffix, _) = protocol_spec(protocol)?;
    endpoint
        .strip_suffix(suffix)
        .map(|base| base.trim_end_matches('/').to_string())
        .filter(|base| !base.is_empty())
        .ok_or_else(|| format!("推理接口地址与协议不匹配：{endpoint}").into())
}

fn probe(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    anthropic: bool,
) -> Result<ProbeReply, String> {
    let request = client.post(endpoint).json(&json!({}));
    let request = if anthropic {
        request
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
    } else {
        request.bearer_auth(api_key)
    };
    let response = request
        .send()
        .map_err(|error| format!("{endpoint}：{}", error.without_url()))?;
    let status = response.status();
    let code = status.as_u16();
    if matches!(code, 401 | 403 | 407) {
        return Err(format!("{endpoint}：认证返回 {status}"));
    }
    if !(status.is_success() || status.is_client_error()) || matches!(code, 408 | 429) {
        return Err(format!("{endpoint}：探测返回 {status}"));
    }
    let html = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("html"));
    let text = response
        .text()
        .map_err(|_| format!("{endpoint}：读取响应失败"))?;
    if matches!(code, 404 | 405 | 410) || html || text.trim_start().starts_with('<') {
        return Ok(ProbeReply::Unrelated);
    }
    let body = serde_json::from_str::<Value>(&text).ok();
    if status.is_success() {
        return Ok(body.map_or(ProbeReply::Unrelated, ProbeReply::Success));
    }
    Ok(ProbeReply::Rejected(code, body))
}

fn is_parameter_error(protocol: &str, body: &Value) -> bool {
    let error = &body["error"];
    if let Some(param) = error["param"].as_str() {
        return matches!(
            (protocol, param),
            (_, "model")
                | ("openai_responses", "input")
                | ("openai_chat" | "anthropic_messages", "messages")
                | ("anthropic_messages", "max_tokens")
        );
    }
    let message = error["message"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    message.ends_with("model must be a nonempty string")
        || message.ends_with("model must be a non-empty string")
        || ((message.contains("required") || message.contains("missing"))
            && message
                .split_ascii_whitespace()
                .any(|word| word.trim_matches(['\'', '"', '`', '.', ',', ':']) == "model"))
}

fn endpoint_candidates(api_url: &str, suffix: &str) -> Vec<String> {
    let base = crate::config::api_base(api_url);
    if base.ends_with("/v1") {
        vec![format!("{base}{suffix}")]
    } else {
        vec![format!("{base}/v1{suffix}"), format!("{base}{suffix}")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tiny_http::{Response, Server};

    #[test]
    fn candidates_cover_root_and_v1_without_duplicate_v1() {
        assert_eq!(
            endpoint_candidates("https://api.example.com", "/responses"),
            [
                "https://api.example.com/v1/responses",
                "https://api.example.com/responses"
            ]
        );
        assert_eq!(
            endpoint_candidates("https://api.example.com/v1", "/chat/completions"),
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
            endpoint_candidates("https://example.com/v1/v1/", "/responses"),
            ["https://example.com/v1/responses"]
        );
    }

    #[test]
    fn recognizes_nonempty_model_error_on_first_versioned_request() {
        let mut paths = Vec::new();
        let (base, result) = mock_detect(None, |request| {
            paths.push(request.url().to_owned());
            reply(
                400,
                r#"{"error":{"param":null,"message":"invalid request: model must be a nonempty string","type":"invalid_request_error"}}"#,
            )
        });
        let result = result.unwrap();
        assert_eq!(paths, ["/v1/responses"]);
        assert_eq!(result.inference_endpoint, format!("{base}/v1/responses"));
        assert!(!result.routing_required);
    }

    #[test]
    fn detects_responses_without_trying_other_protocols() {
        let mut paths = Vec::new();
        let (_, result) = mock_detect(None, |request| {
            paths.push(request.url().to_owned());
            reply(
                400,
                r#"{"error":{"message":"Missing required parameter: model","param":"model"}}"#,
            )
        });
        let result = result.unwrap();
        assert_eq!(paths, ["/v1/responses"]);
        assert_eq!(result.protocol, "openai_responses");
        assert!(!result.routing_required);
    }

    #[test]
    fn detects_chat_when_responses_is_missing() {
        let mut paths = Vec::new();
        let (_, result) = mock_detect(None, |request| {
            paths.push(request.url().to_owned());
            let status = if request.url().ends_with("/responses") {
                404
            } else {
                400
            };
            reply(
                status,
                r#"{"error":{"message":"Missing required parameter: model","param":"model"}}"#,
            )
        });
        let result = result.unwrap();
        assert_eq!(
            paths,
            ["/v1/responses", "/responses", "/v1/chat/completions"]
        );
        assert_eq!(result.protocol, "openai_chat");
        assert!(result.routing_required);
    }

    #[test]
    fn detects_anthropic_after_openai_protocols_are_missing() {
        let (base, result) = mock_detect(None, |request| {
            if request.url().ends_with("/messages") {
                assert_eq!(header(request, "x-api-key"), Some("key"));
                assert_eq!(header(request, "anthropic-version"), Some("2023-06-01"));
                reply(
                    400,
                    r#"{"error":{"message":"Missing required parameter: model","param":"model"}}"#,
                )
            } else {
                reply(404, "not found")
            }
        });
        let result = result.unwrap();
        assert_eq!(result.inference_endpoint, format!("{base}/v1/messages"));
        assert_eq!(result.protocol, "anthropic_messages");
        assert!(result.routing_required);
        assert!(result.anthropic_auth);
    }

    type MockResponse = Response<std::io::Cursor<Vec<u8>>>;

    fn reply(status: u16, text: impl Into<String>) -> MockResponse {
        Response::from_string(text).with_status_code(status)
    }

    // Let detection finish the server loop: a confirmed response can skip any later probes.
    fn mock_detect(
        protocol: Option<&str>,
        mut respond: impl FnMut(&tiny_http::Request) -> MockResponse + Send,
    ) -> (String, Result<Detection, Box<dyn Error>>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr());
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                while let Some(request) = server.recv_timeout(Duration::from_secs(5)).unwrap() {
                    let response = respond(&request);
                    request.respond(response).unwrap();
                }
            });
            let result = match protocol {
                Some(protocol) => detect_protocol(&base, "key", protocol),
                None => detect(&base, "key"),
            };
            server.unblock();
            result
        });
        (base, result)
    }

    #[test]
    fn generic_rejection_on_existing_route_is_detected() {
        let (base, result) = mock_detect(None, |request| match request.url() {
            "/v1/responses" => reply(
                400,
                r#"{"code":"INVALID_REQUEST","message":"请求参数错误"}"#,
            ),
            _ => reply(404, "404 page not found"),
        });
        let result = result.unwrap();
        assert_eq!(result.protocol, "openai_responses");
        assert_eq!(result.inference_endpoint, format!("{base}/v1/responses"));
        assert!(result.models.is_none());
    }

    #[test]
    fn distinct_error_codes_can_identify_a_real_route_even_with_the_same_http_status() {
        let (base, result) = mock_detect(None, |request| match request.url() {
            "/chat/completions" => reply(400, r#"{"error":{"code":"INVALID_REQUEST"}}"#),
            _ => reply(400, r#"{"error":{"code":"NO_SUCH_ROUTE"}}"#),
        });
        assert_eq!(
            result.unwrap().inference_endpoint,
            format!("{base}/chat/completions")
        );
    }

    #[test]
    fn spa_html_fallback_is_not_treated_as_protocol_support() {
        let (_, result) = mock_detect(None, |_| {
            reply(200, "<!doctype html><html></html>").with_header(
                tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap(),
            )
        });
        assert!(result.is_err());
    }

    #[test]
    fn html_fallback_on_unknown_path_does_not_hide_real_v1_endpoint() {
        let (base, result) = mock_detect(None, |request| match request.url() {
            "/v1/messages" => reply(
                400,
                r#"{"type":"error","error":{"message":"model is required"}}"#,
            ),
            _ => reply(200, "<!doctype html><html></html>"),
        });
        let result = result.unwrap();
        assert_eq!(result.protocol, "anthropic_messages");
        assert_eq!(result.inference_endpoint, format!("{base}/v1/messages"));
        assert!(result.anthropic_auth);
    }

    #[test]
    fn unrelated_success_responses_are_not_routes_even_if_unknown_paths_return_404() {
        let (_, result) = mock_detect(None, |request| match request.url() {
            "/v1/responses" => reply(200, "  <!doctype html><html>login</html>"),
            "/responses" => reply(200, "Login")
                .with_header(tiny_http::Header::from_bytes("Content-Type", "text/html").unwrap()),
            "/v1/chat/completions" => reply(200, r#"{"object":"response"}"#),
            "/chat/completions" => reply(200, r#"{"ok":true}"#),
            _ => reply(404, "not found"),
        });
        assert!(result.is_err());
    }

    #[test]
    fn masked_gateway_error_is_not_treated_as_route_evidence() {
        let (_, result) = mock_detect(None, |_| reply(400, r#"{"error":"bad request"}"#));
        assert!(result.is_err());
    }

    #[test]
    fn path_echoes_in_json_and_text_are_not_route_evidence() {
        let (_, result) = mock_detect(None, |request| {
            let message = format!("Invalid path: POST {}", request.url());
            if request.url().starts_with("/v1/") {
                reply(400, json!({"error": {"message": message}}).to_string())
            } else {
                reply(400, message)
            }
        });
        assert!(result.is_err());
    }

    #[test]
    fn confirmed_protocol_outranks_a_generic_rejection_without_a_baseline_round_trip() {
        let mut paths = Vec::new();
        let (base, result) = mock_detect(None, |request| {
            paths.push(request.url().to_owned());
            match request.url() {
                "/v1/responses" => reply(400, r#"{"code":"INVALID_REQUEST"}"#),
                "/responses" => reply(200, "<html>login</html>"),
                "/v1/chat/completions" => reply(200, r#"{"object":"chat.completion"}"#),
                _ => reply(404, "not found"),
            }
        });
        let result = result.unwrap();
        assert_eq!(result.protocol, "openai_chat");
        assert_eq!(
            result.inference_endpoint,
            format!("{base}/v1/chat/completions")
        );
        assert_eq!(
            paths,
            ["/v1/responses", "/responses", "/v1/chat/completions"]
        );
    }

    #[test]
    fn path_containing_model_is_not_a_validation_error_and_messages_identifies_chat() {
        let (_, result) = mock_detect(None, |request| match request.url() {
            "/v1/responses" => reply(400, r#"{"message":"Missing route: /model/v1/responses"}"#),
            "/v1/chat/completions" => reply(
                400,
                r#"{"error":{"param":"messages","message":"Missing required parameter: messages"}}"#,
            ),
            _ => reply(404, "not found"),
        });
        assert_eq!(result.unwrap().protocol, "openai_chat");
    }

    #[test]
    fn confirmed_root_outranks_a_versioned_generic_rejection() {
        let (base, result) = mock_detect(None, |request| match request.url() {
            "/v1/responses" => reply(400, "bad request"),
            "/responses" => reply(422, r#"{"error":{"param":"model"}}"#),
            _ => reply(404, "not found"),
        });
        assert_eq!(
            result.unwrap().inference_endpoint,
            format!("{base}/responses")
        );
    }

    #[test]
    fn failed_baseline_does_not_validate_a_generic_rejection() {
        for status in [302, 401, 403, 408, 429, 500] {
            let (_, result) = mock_detect(None, |request| match request.url() {
                "/v1/responses" => reply(400, "bad request"),
                path if path.ends_with(BASELINE_PROBE_PATH) => reply(status, "error"),
                _ => reply(404, "not found"),
            });
            assert!(result.is_err(), "baseline {status}");
        }
    }

    fn header<'a>(request: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
        request
            .headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str())
    }

    #[test]
    fn unreadable_baseline_does_not_validate_a_generic_rejection() {
        use std::io::Write;
        for malformed in [
            "invalid HTTP response\r\n\r\n",
            "HTTP/1.1 400 Bad Request\r\nTransfer-Encoding: chunked\r\n\r\ninvalid chunk\r\n",
        ] {
            let server = Server::http("127.0.0.1:0").unwrap();
            let base = format!("http://{}/v1", server.server_addr());
            let handle = thread::spawn(move || {
                while let Some(request) = server.recv_timeout(Duration::from_secs(5)).unwrap() {
                    if request.url().ends_with(BASELINE_PROBE_PATH) {
                        let mut writer = request.into_writer();
                        writer.write_all(malformed.as_bytes()).unwrap();
                        writer.flush().unwrap();
                        return;
                    }
                    let status = if request.url() == "/v1/responses" {
                        400
                    } else {
                        404
                    };
                    request.respond(reply(status, "error")).unwrap();
                }
                panic!("expected a baseline probe");
            });
            let error = detect(&base, "key").unwrap_err();
            handle.join().unwrap();
            assert!(error.to_string().contains(BASELINE_PROBE_PATH));
        }
    }

    #[test]
    fn baseline_is_shared_only_with_the_same_root_and_authentication() {
        let mut baselines = Vec::new();
        let (base, result) = mock_detect(None, |request| {
            if request.url().ends_with(BASELINE_PROBE_PATH) {
                let anthropic = header(request, "x-api-key") == Some("key");
                baselines.push((request.url().to_owned(), anthropic));
                if anthropic {
                    assert_eq!(header(request, "anthropic-version"), Some("2023-06-01"));
                    assert_eq!(header(request, "authorization"), None);
                    return reply(404, "not found");
                }
                assert_eq!(header(request, "authorization"), Some("Bearer key"));
            }
            reply(400, "bad request")
        });
        let result = result.unwrap();
        assert_eq!(result.inference_endpoint, format!("{base}/v1/messages"));
        assert!(result.anthropic_auth);
        assert_eq!(
            baselines,
            [
                (format!("/v1/{BASELINE_PROBE_PATH}"), false),
                (format!("/{BASELINE_PROBE_PATH}"), false),
                (format!("/v1/{BASELINE_PROBE_PATH}"), true),
            ]
        );
    }

    #[test]
    fn forced_protocol_falls_back_to_models_endpoint_when_probes_are_rejected() {
        let mut paths = Vec::new();
        let (base, result) = mock_detect(Some("openai_chat"), |request| {
            paths.push(request.url().to_owned());
            if request.method() == &tiny_http::Method::Get {
                reply(200, r#"{"data":[{"id":"m"}]}"#)
            } else {
                reply(403, "blocked")
            }
        });
        let result = result.unwrap();
        assert_eq!(result.protocol, "openai_chat");
        assert_eq!(
            result.inference_endpoint,
            format!("{base}/v1/chat/completions")
        );
        assert!(result.routing_required);
        assert_eq!(result.models.as_ref().unwrap().base, format!("{base}/v1"));
        assert!(
            serde_json::to_value(result)
                .unwrap()
                .get("models")
                .is_none()
        );
        assert_eq!(
            paths,
            ["/v1/chat/completions", "/chat/completions", "/v1/models"]
        );
    }

    #[test]
    fn forced_anthropic_protocol_reuses_models_from_the_unversioned_root() {
        let mut paths = Vec::new();
        let (base, result) = mock_detect(Some("anthropic_messages"), |request| {
            paths.push(request.url().to_owned());
            assert_eq!(header(request, "x-api-key"), Some("key"));
            assert_eq!(header(request, "anthropic-version"), Some("2023-06-01"));
            match request.url() {
                "/v1/models" => reply(200, "<html></html>"),
                "/models" => reply(200, r#"{"data":[{"id":"m"}]}"#),
                _ => reply(403, "blocked"),
            }
        });
        let result = result.unwrap();
        assert_eq!(result.inference_endpoint, format!("{base}/messages"));
        assert_eq!(result.models.unwrap().base, base);
        assert_eq!(
            paths,
            ["/v1/messages", "/messages", "/v1/models", "/models"]
        );
    }

    #[test]
    fn confirmed_manual_protocol_does_not_request_models() {
        let mut paths = Vec::new();
        let (_, result) = mock_detect(Some("anthropic_messages"), |request| {
            paths.push(request.url().to_owned());
            reply(200, r#"{"type":"message"}"#)
        });
        assert!(result.unwrap().models.is_none());
        assert_eq!(paths, ["/v1/messages"]);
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
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .expect("request")
                    .respond(Response::empty(StatusCode(500)))
                    .unwrap();
            }
        });
        assert!(detect(&endpoint, "fixture").is_err());
        thread.join().unwrap();
    }
}
