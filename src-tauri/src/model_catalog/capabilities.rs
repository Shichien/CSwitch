//! Model metadata crosses three trust boundaries. Only the local Codex cache
//! can supply instructions. Publisher metadata describes the model, whereas
//! wire formats, accelerated service and compaction identities belong to a route.
use serde_json::{Map, Value, json};

type Fields = Map<String, Value>;

fn allowed(key: &str, value: &Value) -> bool {
    let text = value.as_str().unwrap_or_default();
    match key {
        "multi_agent_version" => matches!(text, "disabled" | "v1" | "v2" | "v3"),
        "multi_agent_reasoning_effort" => matches!(
            text,
            "none"
                | "minimal"
                | "low"
                | "medium"
                | "high"
                | "xhigh"
                | "max"
                | "ultra"
                | "persistent"
        ),
        "tool_mode" => matches!(text, "direct" | "code_mode" | "code_mode_only"),
        "default_verbosity" => matches!(text, "low" | "medium" | "high"),
        "default_reasoning_summary" => matches!(text, "none" | "auto" | "concise" | "detailed"),
        "web_search_tool_type" => matches!(text, "text" | "text_and_image"),
        "apply_patch_tool_type" => text == "freeform",
        "shell_type" => matches!(
            text,
            "default" | "unified_exec" | "disabled" | "local" | "shell_command"
        ),
        "skill_catalog_layout" => {
            matches!(text, "legacy" | "descriptions" | "descriptions_and_names")
        }
        "context_window" | "max_context_window" | "auto_compact_token_limit" => {
            value.as_i64().is_some_and(|n| n > 0)
        }
        "effective_context_window_percent" => matches!(value.as_i64(), Some(1..=100)),
        "truncation_policy" => {
            matches!(value["mode"].as_str(), Some("bytes" | "tokens"))
                && value["limit"].as_i64().is_some_and(|n| n > 0)
        }
        "comp_hash" => !text.is_empty() && text.len() <= 256 && !text.chars().any(char::is_control),
        "service_tiers" => value.as_array().is_some_and(|tiers| {
            tiers.iter().all(|tier| {
                ["id", "name", "description"]
                    .iter()
                    .all(|key| tier[*key].is_string())
                    && tier["id"] != ""
            })
        }),
        "additional_speed_tiers" | "experimental_supported_tools" => value
            .as_array()
            .is_some_and(|a| a.iter().all(Value::is_string)),
        _ => value.is_boolean(),
    }
}

// Explicit false, disabled, v1, and an empty tier list must override a richer
// local entry. Never let a provider configure approvals, prompts or tool names.
const MODEL_FIELDS: &[&str] = &[
    "multi_agent_version",
    "multi_agent_reasoning_effort",
    "multi_agent_tools_in_code_mode",
    "support_verbosity",
    "default_verbosity",
    "default_reasoning_summary",
    "supports_reasoning_summary_parameter",
    "supports_reasoning_effort_updates",
    "supports_image_detail_original",
    "web_search_tool_type",
    "supports_search_tool",
    "context_window",
    "max_context_window",
    "auto_compact_token_limit",
    "effective_context_window_percent",
];
const ROUTE_FIELDS: &[&str] = &[
    "tool_mode",
    "use_responses_lite",
    "service_tiers",
    "additional_speed_tiers",
    "comp_hash",
];
const CODEX_FIELDS: &[&str] = &[
    "shell_type",
    "truncation_policy",
    "apply_patch_tool_type",
    "experimental_supported_tools",
    "skill_catalog_layout",
    "defer_skill_tools",
    "short_skill_tool_descriptions",
    "include_skills_usage_instructions",
    "include_plugin_usage_instructions",
    "include_apps_usage_instructions",
    "deferred_message_user_tools",
    "defer_environment_context",
    "supports_experimental_context",
    "code_mode_all_tools_schema",
    "compress_skill_paths",
    "pathless_host_skills",
    "node_repl_disabled",
    "node_repl_auto_review_required",
];

fn select(source: &Value, keys: &[&str], dest: &mut Fields) {
    for &key in keys {
        if let Some(v) = source.get(key).filter(|v| allowed(key, v)) {
            dest.insert(key.into(), v.clone());
        }
    }
}

pub(super) fn provider(source: &Value) -> Fields {
    let mut fields = Fields::new();
    select(source, MODEL_FIELDS, &mut fields);
    select(source, ROUTE_FIELDS, &mut fields);
    fields
}

pub(super) fn published(source: &Value) -> Fields {
    let mut fields = Fields::new();
    select(source, MODEL_FIELDS, &mut fields);
    select(source, CODEX_FIELDS, &mut fields);
    // Codex omits this field when true during serialization of ModelInfo.
    if source.get("supports_reasoning_summary_parameter").is_none()
        && source["shell_type"].is_string()
    {
        fields.insert("supports_reasoning_summary_parameter".into(), json!(true));
    }
    fields
}

pub(super) fn apply(
    model: &mut Value,
    saved: &Value,
    cache: &Value,
    protocol: &str,
    preferences: &super::CatalogPreferences,
) {
    let native = protocol == "openai_responses";
    if let Some(text) = cache["base_instructions"].as_str() {
        model["base_instructions"] = json!(text);
    }
    if cache["model_messages"]["instructions_template"].is_string() {
        model["model_messages"] = cache["model_messages"].clone();
    }
    let mut fields = published(&saved["published_capabilities"]);
    fields.extend(published(cache));
    if native {
        let route = provider(&saved["provider_capabilities"]);
        // A custom endpoint can have a larger window. Do not silently clamp
        // the user's explicit override to a different provider's ceiling.
        if !route.contains_key("max_context_window")
            && let Some(limit) = fields.get("max_context_window").and_then(Value::as_i64)
            && [
                preferences.context_window,
                route.get("context_window").and_then(Value::as_i64),
            ]
            .into_iter()
            .flatten()
            .any(|n| n > limit)
        {
            fields.remove("max_context_window");
        }
        // Codex silently omits an explicitly selected tier if it is absent
        // from service_tiers. Old profiles predate rich provider manifests.
        // Restore only a matching choice, never a new default or a price.
        if !route.contains_key("service_tiers")
            && let Some(selected) = preferences.service_tier.as_deref()
            && let Some(tier) = cache["service_tiers"].as_array().and_then(|tiers| {
                tiers
                    .iter()
                    .find(|t| t["id"] == selected && t["name"].is_string())
            })
        {
            fields.insert(
                "service_tiers".into(),
                json!([{
                    "id": selected, "name": tier["name"],
                    "description": "使用当前供应商的服务档位和计费规则。"
                }]),
            );
        }
        fields.extend(route);
        // Lite omits hosted web_search. Codex can replace it with web.run only
        // for a provider that explicitly supports a standalone search endpoint.
        if !preferences.lite_preserves_search
            && fields.get("use_responses_lite") == Some(&Value::Bool(true))
        {
            fields.insert("use_responses_lite".into(), json!(false));
        }
        if fields.get("support_verbosity") == Some(&Value::Bool(false)) {
            fields.remove("default_verbosity");
        }
        if fields.get("supports_reasoning_summary_parameter") == Some(&Value::Bool(false)) {
            fields.insert("default_reasoning_summary".into(), json!("none"));
        }
        if let Some(limit) = fields.get("max_context_window").and_then(Value::as_i64)
            && fields
                .get("context_window")
                .and_then(Value::as_i64)
                .is_some_and(|n| n > limit)
        {
            fields.insert("context_window".into(), json!(limit));
        }
        model.as_object_mut().expect("model entry").extend(fields);
    } else {
        // The local bridges pass reasoning effort, not the native Responses
        // tool protocol or reasoning summary / configuration update items.
        model["supports_reasoning_summary_parameter"] = json!(false);
        model["default_reasoning_summary"] = json!("none");
        model
            .as_object_mut()
            .expect("model entry")
            .remove("supports_reasoning_effort_updates");
        if let Some(tools) = fields.remove("experimental_supported_tools") {
            model["experimental_supported_tools"] = tools;
        }
    }
    let v2 = matches!(model["multi_agent_version"].as_str(), Some("v2" | "v3"));
    if !v2 {
        let obj = model.as_object_mut().expect("model entry");
        obj.remove("multi_agent_reasoning_effort");
        obj.remove("multi_agent_tools_in_code_mode");
    }
    if let Some(tools) = model["experimental_supported_tools"].as_array_mut() {
        tools.retain(|key| match key.as_str() {
            Some(
                "request_user_input_async"
                | "send_message_to_user_async"
                | "send_user_message_async"
                | "request_user_input",
            ) => true,
            Some("multi_agent_v2_in_code_mode") => native && v2,
            Some("clock" | "literature_search_query") => native,
            _ => false,
        });
    }
}
