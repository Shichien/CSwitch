use super::*;
use tiny_http::{Response, Server};

fn render(rows: &[Value], local: &[Value], protocol: &str, window: Option<i64>) -> Vec<Value> {
    let store = serde_json::to_vec(&json!({"models":rows})).unwrap();
    let cache = serde_json::to_vec(&json!({"models":local})).unwrap();
    let bytes = codex_catalog_with_context(
        &store,
        Some(&cache),
        protocol,
        &CatalogPreferences {
            context_window: window,
            ..Default::default()
        },
    )
    .unwrap();
    serde_json::from_slice::<Catalog>(&bytes).unwrap().models
}

fn native() -> Value {
    json!({
        "slug":"gpt-test", "model_messages":{"instructions_template":"local"},
        "multi_agent_version":"v2", "multi_agent_reasoning_effort":"xhigh",
        "multi_agent_tools_in_code_mode":true, "shell_type":"unified_exec",
        "tool_mode":"code_mode_only", "use_responses_lite":true, "comp_hash":"other-route",
        "supports_search_tool":true, "support_verbosity":true, "default_verbosity":"low",
        "supports_image_detail_original":true,"supports_reasoning_effort_updates":true,
        "apply_patch_tool_type":"freeform", "web_search_tool_type":"text_and_image",
        "context_window":272000, "max_context_window":872000,
        "effective_context_window_percent":95, "truncation_policy":{"mode":"tokens","limit":10000},
        "input_modalities":["text","image","audio"],"include_apps_usage_instructions":false,
        "node_repl_auto_review_required":true,
        "experimental_supported_tools":["request_user_input_async","clock","literature_search_query","multi_agent_v2_in_code_mode"],
        "service_tiers":[{"id":"priority","name":"Fast","description":"official"}],
        "available_access_programs":{"private":true}, "upgrade":{"model":"not-in-list"}
    })
}

#[test]
fn native_catalog_restores_worker_tools_and_local_model_behavior_by_exact_slug() {
    let source = native();
    let rows = [
        json!({"slug":"gpt-test"}),
        json!({"slug":"gpt-test-alias"}),
        json!({"slug":"GPT-Test"}),
    ];
    let models = render(
        &rows,
        std::slice::from_ref(&source),
        "openai_responses",
        Some(1_000_000),
    );
    let m = &models[0];
    for field in [
        "multi_agent_version",
        "multi_agent_reasoning_effort",
        "multi_agent_tools_in_code_mode",
        "shell_type",
        "truncation_policy",
        "apply_patch_tool_type",
        "web_search_tool_type",
        "supports_search_tool",
        "supports_image_detail_original",
        "experimental_supported_tools",
        "support_verbosity",
        "default_verbosity",
        "context_window",
        "effective_context_window_percent",
        "include_apps_usage_instructions",
        "node_repl_auto_review_required",
        "model_messages",
    ] {
        assert_eq!(m[field], source[field], "{field}");
    }
    assert_eq!(m["supports_reasoning_summary_parameter"], true);
    for key in [
        "max_context_window",
        "comp_hash",
        "tool_mode",
        "use_responses_lite",
        "available_access_programs",
        "service_tiers",
        "upgrade",
    ] {
        assert!(m.get(key).is_none(), "{key}");
    }
    for alias in &models[1..] {
        assert!(alias.get("multi_agent_version").is_none());
        assert!(alias.get("model_messages").is_none());
        assert_eq!(alias["experimental_supported_tools"], json!([]));
    }
    let normal = render(&rows, &[source], "openai_responses", None);
    assert_eq!(normal[0]["max_context_window"], 872000);
}

#[test]
fn provider_restrictions_and_native_protocol_flags_are_respected_without_trusting_instructions() {
    let row = json!({"slug":"gpt-test", "provider_capabilities":{
        "multi_agent_version":"disabled", "supports_search_tool":false, "support_verbosity":false,
        "max_context_window":64000, "effective_context_window_percent":120,
        "tool_mode":"direct", "use_responses_lite":false, "comp_hash":"this-route",
        "service_tiers":[], "experimental_supported_tools":["untrusted"],
        "node_repl_auto_review_required":false,"base_instructions":"untrusted","guardian":{},
        "model_messages":{"instructions_template":"untrusted"}}});
    let m = &render(&[row], &[native()], "openai_responses", Some(1_000_000))[0];
    assert_eq!(m["multi_agent_version"], "disabled");
    assert!(m.get("multi_agent_reasoning_effort").is_none());
    assert!(m.get("multi_agent_tools_in_code_mode").is_none());
    assert!(
        !m["experimental_supported_tools"]
            .as_array()
            .unwrap()
            .contains(&json!("multi_agent_v2_in_code_mode"))
    );
    assert_eq!(m["max_context_window"], 64000);
    assert_eq!(m["context_window"], 64000);
    assert!(m.get("default_verbosity").is_none());
    assert_eq!(m["effective_context_window_percent"], 95);
    assert_eq!(m["comp_hash"], "this-route");
    assert_eq!(m["service_tiers"], json!([]));
    assert_eq!(m["node_repl_auto_review_required"], true);
    assert_eq!(m["tool_mode"], "direct");
    for key in [
        "use_responses_lite",
        "supports_search_tool",
        "support_verbosity",
    ] {
        assert_eq!(m[key], false, "{key}");
    }
    assert_eq!(m["model_messages"]["instructions_template"], "local");
    assert!(m.get("guardian").is_none());
    assert!(!m.to_string().contains("untrusted"));
}

#[test]
fn bridges_do_not_advertise_native_protocol_features() {
    let saved = json!({"slug":"gpt-test","provider_capabilities":{"multi_agent_version":"v2","tool_mode":"code_mode_only","use_responses_lite":true},"provider_input_modalities":["audio"]});
    for protocol in ["openai_chat", "anthropic_messages"] {
        let m = &render(std::slice::from_ref(&saved), &[native()], protocol, None)[0];
        assert_eq!(m["input_modalities"], json!(["text"]));
        assert_eq!(
            m["experimental_supported_tools"],
            json!(["request_user_input_async"])
        );
        assert_eq!(m["supports_reasoning_summary_parameter"], false);
        for field in [
            "supports_search_tool",
            "multi_agent_version",
            "tool_mode",
            "use_responses_lite",
            "supports_reasoning_effort_updates",
            "comp_hash",
            "service_tiers",
        ] {
            assert!(m.get(field).is_none(), "{field}")
        }
    }
}

#[test]
fn published_fallback_survives_an_offline_refresh_and_invalid_optional_cache() {
    let first = build_from_public_catalog(
        tests::fixture_models(&["gpt-test"]),
        false,
        vec![],
        || Ok(vec![native()]),
        || Ok(Arc::new(Registry::new())),
    )
    .unwrap();
    let old = serde_json::from_slice::<Catalog>(&first.bytes).unwrap();
    let second = build_from_public_catalog(
        tests::fixture_models(&["gpt-test"]),
        false,
        old.models,
        || Err("offline".into()),
        || Err("offline".into()),
    )
    .unwrap();
    for cache in [
        None,
        Some(&b"{"[..]),
        Some(&br#"{"models":[{"slug":"gpt-test","default_verbosity":"medium"}]}"#[..]),
    ] {
        let bytes = codex_catalog(&second.bytes, cache, "openai_responses").unwrap();
        let rows = serde_json::from_slice::<Catalog>(&bytes).unwrap();
        let m = &rows.models[0];
        assert_eq!(m["multi_agent_version"], "v2");
        assert_eq!(m["multi_agent_reasoning_effort"], "xhigh");
        assert_eq!(m["truncation_policy"]["mode"], "tokens");
        assert!(m.get("model_messages").is_none());
        assert!(m.get("published_capabilities").is_none());
    }
}

#[test]
fn supplemental_manifest_is_bound_to_the_same_endpoint_and_current_ids() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr());
    let join = std::thread::spawn(move || {
        let request = server.recv().unwrap();
        assert_eq!(request.url(), "/v1/models?format=codex");
        request.respond(Response::from_string(r#"{"models":[{"slug":"gpt-test","multi_agent_version":"v2","tool_mode":"code_mode","use_responses_lite":true,"context_window":64000,"service_tiers":[{"id":"priority","name":"Fast","description":"Fast"}],"model_messages":{"instructions_template":"external"},"base_instructions":"external"},{"slug":"hidden","multi_agent_version":"v3"}]}"#)).unwrap();
    });
    let mut p = tests::fixture_models(&["gpt-test"]);
    p.base = format!("{url}/v1");
    p.capabilities
        .insert("gpt-test".into(), json!({"context_window":72000}));
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap();
    enrich_codex_models(&client, &url, "fixture", &mut p, &[]);
    join.join().unwrap();
    assert_eq!(p.capabilities.len(), 1);
    let meta = &p.capabilities["gpt-test"];
    assert_eq!(meta["context_window"], 72000);
    assert_eq!(meta["multi_agent_version"], "v2");
    assert_eq!(meta["tool_mode"], "code_mode");
    assert_eq!(meta["use_responses_lite"], true);
    assert_eq!(meta["service_tiers"][0]["id"], "priority");
    assert!(!meta.to_string().contains("external"));
}

#[test]
fn selected_service_tier_survives_legacy_profiles_without_overriding_a_route_restriction() {
    let cache = serde_json::to_vec(&json!({"models":[native()]})).unwrap();
    for (protocol, explicit, selected, expected) in [
        ("openai_responses", false, "priority", true),
        ("openai_responses", true, "priority", false),
        ("openai_responses", false, "unavailable", false),
        ("openai_chat", false, "priority", false),
    ] {
        let mut row = json!({"slug":"gpt-test"});
        if explicit {
            row["provider_capabilities"] = json!({"service_tiers":[]});
        }
        let store = serde_json::to_vec(&json!({"models":[row]})).unwrap();
        let prefs = CatalogPreferences {
            service_tier: Some(selected.into()),
            ..Default::default()
        };
        let out = codex_catalog_with_context(&store, Some(&cache), protocol, &prefs).unwrap();
        let result = serde_json::from_slice::<Catalog>(&out).unwrap();
        let model = &result.models[0];
        assert_eq!(model["service_tiers"][0]["id"] == "priority", expected);
        assert!(model.get("default_service_tier").is_none());
        assert_ne!(model["service_tiers"][0]["description"], "official");
    }
}

#[test]
fn responses_lite_cannot_silently_remove_web_search() {
    let saved=br#"{"models":[{"slug":"gpt-test","provider_capabilities":{"use_responses_lite":true,"tool_mode":"code_mode_only","multi_agent_version":"v2"}}]}"#;
    for enabled in [false, true] {
        let prefs = CatalogPreferences {
            lite_preserves_search: enabled,
            ..Default::default()
        };
        let out = codex_catalog_with_context(saved, None, "openai_responses", &prefs).unwrap();
        let models = serde_json::from_slice::<Catalog>(&out).unwrap();
        let m = &models.models[0];
        assert_eq!(m["use_responses_lite"], enabled);
        assert_eq!(m["multi_agent_version"], "v2");
        assert_eq!(m["tool_mode"], "code_mode_only");
    }
}
