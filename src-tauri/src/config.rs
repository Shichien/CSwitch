use serde_json::{Value, json};
use std::error::Error;
use toml_edit::{DocumentMut, Item, Table, value};
use url::Url;

pub(crate) const LEGACY_RESPONSE_STORAGE: &str = "disable_response_storage";
const CUSTOM_PROVIDER_ID: &str = "custom";
const OFFICIAL_PROVIDER_ID: &str = "openai";
pub(crate) const HTTP_ROUTE_PROVIDER_ID: &str = "cswitch_local";
const AUTH_FIELDS: &[&str] = &[
    "requires_openai_auth",
    "env_key",
    "env_key_instructions",
    "experimental_bearer_token",
    "auth",
    "aws",
];

fn clear_provider_auth(table: &mut dyn toml_edit::TableLike) {
    for field in AUTH_FIELDS {
        table.remove(field);
    }
    for field in ["http_headers", "env_http_headers"] {
        if let Some(headers) = table.get_mut(field).and_then(Item::as_table_like_mut) {
            let names: Vec<_> = headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(name, _)| name.to_string())
                .collect();
            for name in names {
                headers.remove(&name);
            }
        }
    }
}

pub(crate) fn uses_managed_file_auth(
    content: &str,
    provider: &str,
) -> Result<bool, Box<dyn Error>> {
    let doc = parse_config(content)?;
    let Some(table) = doc
        .get("model_providers")
        .and_then(Item::as_table_like)
        .and_then(|providers| providers.get(provider))
        .and_then(Item::as_table_like)
    else {
        return Ok(false);
    };
    Ok(!doc.contains_key("experimental_bearer_token")
        && table.get("requires_openai_auth").and_then(Item::as_bool) == Some(true)
        && ["env_key", "experimental_bearer_token", "auth", "aws"]
            .iter()
            .all(|field| !table.contains_key(field))
        && ["http_headers", "env_http_headers"].iter().all(|field| {
            table
                .get(field)
                .and_then(Item::as_table_like)
                .is_none_or(|headers| {
                    !headers
                        .iter()
                        .any(|(key, _)| key.eq_ignore_ascii_case("authorization"))
                })
        }))
}

pub(crate) fn api_key_from_auth(auth: &[u8]) -> Result<Option<String>, Box<dyn Error>> {
    let document: Value = match serde_json::from_slice(auth) {
        Ok(Value::Object(document)) => Value::Object(document),
        _ => return Ok(None),
    };
    Ok(document
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string))
}

pub(crate) fn normalize_api_url(input: &str) -> Result<String, Box<dyn Error>> {
    let input = input.trim().trim_end_matches('/');
    let parsed = Url::parse(input).map_err(|error| format!("API URL 无效：{error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("API URL 只支持 http 或 https".into());
    }
    if parsed.host_str().is_none() || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("API URL 必须是没有查询参数和片段的基础地址".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("API URL 不能包含用户名或密码".into());
    }
    Ok(api_base(parsed.as_str()).to_string())
}

/// Collapse only repeated trailing version segments, preserving the host and tenant path.
pub(crate) fn api_base(input: &str) -> &str {
    let mut base = input.trim_end_matches('/');
    let path_start = base.find("://").map_or(0, |i| i + 3);
    while base[path_start..].ends_with("/v1/v1") {
        base = &base[..base.len() - 3];
    }
    base
}

pub(crate) fn validate_api_key(input: &str) -> Result<&str, Box<dyn Error>> {
    let key = input.trim();
    if key.is_empty() {
        return Err("API Key 不能为空".into());
    }
    if key.chars().any(char::is_whitespace) {
        return Err("API Key 不能包含空白字符".into());
    }
    Ok(key)
}

pub(crate) fn validate_provider_name(input: &str) -> Result<&str, Box<dyn Error>> {
    let name = input.trim();
    if name.is_empty() {
        return Err("供应商名称不能为空".into());
    }
    if name.chars().count() > 80 {
        return Err("供应商名称不能超过 80 个字符".into());
    }
    if name.chars().any(char::is_control) {
        return Err("供应商名称不能包含控制字符".into());
    }
    Ok(name)
}

pub(crate) fn build_provider_config(
    original: &str,
    name: &str,
    api_url: &str,
    api_key: &str,
) -> Result<String, Box<dyn Error>> {
    validate_api_key(api_key)?;
    let mut document = parse_config(original)?;
    document.remove("experimental_bearer_token");
    document["model_provider"] = value(CUSTOM_PROVIDER_ID);
    if !document.contains_key("model_providers") {
        let mut providers = Table::new();
        providers.set_implicit(true);
        document["model_providers"] = Item::Table(providers);
    }
    let providers = document["model_providers"]
        .as_table_mut()
        .ok_or("config.toml 中的 model_providers 不是表")?;
    if !providers
        .get(CUSTOM_PROVIDER_ID)
        .is_some_and(|item| item.is_table())
    {
        providers[CUSTOM_PROVIDER_ID] = Item::Table(Table::new());
    }
    let provider = providers[CUSTOM_PROVIDER_ID]
        .as_table_mut()
        .ok_or("config.toml 中的 custom 供应商不是表")?;
    clear_provider_auth(provider);
    provider["name"] = value(name);
    provider["base_url"] = value(api_url);
    provider["wire_api"] = value("responses");
    provider["requires_openai_auth"] = value(true);
    provider.remove("experimental_bearer_token");
    Ok(document.to_string())
}

pub(crate) fn build_provider_config_from_snapshot(
    original: &str,
    snapshot: &str,
    name: &str,
    api_url: &str,
    api_key: &str,
) -> Result<String, Box<dyn Error>> {
    let source = parse_config(snapshot)?;
    let source_id = selected_provider(snapshot)?;
    let provider = source
        .get("model_providers")
        .and_then(Item::as_table_like)
        .and_then(|providers| providers.get(&source_id));
    let mut doc = parse_config(original)?;
    let live_provider = doc
        .get("model_providers")
        .and_then(Item::as_table_like)
        .and_then(|providers| providers.get(&source_id));
    let same_provider = selected_provider(original)? == source_id
        && live_provider.zip(provider).is_some_and(|(a, b)| {
            ["name", "base_url"].iter().all(|field| {
                a.get(field).and_then(Item::as_str) == b.get(field).and_then(Item::as_str)
            })
        });
    let provider = if same_provider {
        live_provider
    } else {
        provider
    }
    .cloned();
    if let Some(provider) = provider.filter(|provider| provider.is_table_like()) {
        if !doc.contains_key("model_providers") {
            let mut providers = Table::new();
            providers.set_implicit(true);
            doc["model_providers"] = Item::Table(providers);
        }
        doc["model_providers"][CUSTOM_PROVIDER_ID] = provider;
    }
    build_provider_config(&doc.to_string(), name, api_url, api_key)
}

pub(crate) fn clear_request_bearer(config: &str) -> Result<String, Box<dyn Error>> {
    let mut document = parse_config(config)?;
    document.remove("experimental_bearer_token");
    if let Some(provider) = document
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.get_mut("custom"))
        .and_then(Item::as_table_like_mut)
    {
        provider.remove("experimental_bearer_token");
    }
    Ok(document.to_string())
}

pub(crate) fn selected_provider(content: &str) -> Result<String, Box<dyn Error>> {
    Ok(parse_config(content)?
        .get("model_provider")
        .and_then(Item::as_str)
        .unwrap_or("openai")
        .to_string())
}

pub(crate) fn provider_base_url(
    content: &str,
    provider: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    let doc = parse_config(content)?;
    let item = if provider == "openai" {
        doc.get("openai_base_url")
    } else {
        doc.get("model_providers")
            .and_then(Item::as_table_like)
            .and_then(|providers| providers.get(provider))
            .and_then(Item::as_table_like)
            .and_then(|table| table.get("base_url"))
    };
    item.map(|item| {
        item.as_str()
            .map(str::to_string)
            .ok_or_else(|| "提供方请求地址不是字符串".into())
    })
    .transpose()
}

pub(crate) fn with_provider_base_url(
    content: &str,
    provider: &str,
    url: Option<&str>,
) -> Result<String, Box<dyn Error>> {
    let mut doc = parse_config(content)?;
    doc.remove("experimental_bearer_token");
    if provider == "openai" {
        if let Some(url) = url {
            doc["openai_base_url"] = value(url);
        } else {
            doc.remove("openai_base_url");
        }
    } else {
        let table = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
            .and_then(|providers| providers.get_mut(provider))
            .and_then(Item::as_table_like_mut)
            .ok_or("当前提供方配置不存在")?;
        if let Some(url) = url {
            table.insert("base_url", value(url));
        } else {
            table.remove("base_url");
        }
        // Previous CSwitch versions stored the third-party bearer here. The local relay owns it now.
        table.remove("experimental_bearer_token");
    }
    Ok(doc.to_string())
}

pub(crate) fn provider_websockets(
    content: &str,
    provider: &str,
) -> Result<Option<bool>, Box<dyn Error>> {
    let doc = parse_config(content)?;
    doc.get("model_providers")
        .and_then(Item::as_table_like)
        .and_then(|providers| providers.get(provider))
        .and_then(Item::as_table_like)
        .and_then(|table| table.get("supports_websockets"))
        .map(|item| {
            item.as_bool()
                .ok_or_else(|| "supports_websockets 不是布尔值".into())
        })
        .transpose()
}

pub(crate) fn capture_route_transport(
    content: &str,
    provider: &str,
) -> Result<crate::profiles::RouteHttpTransport, Box<dyn Error>> {
    let doc = parse_config(content)?;
    Ok(crate::profiles::RouteHttpTransport {
        // Preserve the original selector's spelling and comments, including its absence.
        previous_model_provider: doc
            .get("model_provider")
            .map(|item| format!("model_provider ={item}\n")),
        previous_websockets: provider_websockets(content, provider)?,
        previous_auth_fields: Some(capture_auth_fields(&doc, provider).to_string()),
    })
}

fn capture_auth_fields(doc: &DocumentMut, provider: &str) -> DocumentMut {
    let mut saved = DocumentMut::new();
    if let Some(item) = doc.get("experimental_bearer_token") {
        saved["experimental_bearer_token"] = item.clone();
    }
    if provider != "openai"
        && let Some(table) = doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .and_then(|providers| providers.get(provider))
            .and_then(Item::as_table_like)
    {
        let mut auth = Table::new();
        for field in AUTH_FIELDS {
            if let Some(item) = table.get(field) {
                auth[field] = item.clone();
            }
        }
        for field in ["http_headers", "env_http_headers"] {
            if let Some(headers) = table.get(field).and_then(Item::as_table_like) {
                let mut saved_headers = Table::new();
                for (key, item) in headers
                    .iter()
                    .filter(|(key, _)| key.eq_ignore_ascii_case("authorization"))
                {
                    saved_headers[key] = item.clone();
                }
                if !saved_headers.is_empty() {
                    auth[field] = Item::Table(saved_headers);
                }
            }
        }
        saved["provider"] = Item::Table(auth);
    }
    saved
}

fn restore_auth_fields(
    content: &str,
    provider: &str,
    saved: Option<&str>,
) -> Result<String, Box<dyn Error>> {
    let Some(saved) = saved else {
        return Ok(content.to_string());
    };
    let saved = parse_config(saved)?;
    let mut doc = parse_config(content)?;
    if let Some(item) = saved.get("experimental_bearer_token") {
        doc["experimental_bearer_token"] = item.clone();
    }
    if provider != "openai" {
        let table = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
            .and_then(|providers| providers.get_mut(provider))
            .and_then(Item::as_table_like_mut)
            .ok_or("待恢复提供方配置不存在")?;
        clear_provider_auth(table);
        if let Some(auth) = saved.get("provider").and_then(Item::as_table_like) {
            for field in AUTH_FIELDS {
                if let Some(item) = auth.get(field) {
                    table.insert(field, item.clone());
                }
            }
            for field in ["http_headers", "env_http_headers"] {
                if let Some(headers) = auth.get(field).and_then(Item::as_table_like) {
                    if !table.contains_key(field) {
                        table.insert(field, Item::Table(Table::new()));
                    }
                    let target = table
                        .get_mut(field)
                        .and_then(Item::as_table_like_mut)
                        .ok_or("待恢复请求头不是表")?;
                    for (key, item) in headers.iter() {
                        target.insert(key, item.clone());
                    }
                }
            }
        }
    }
    Ok(doc.to_string())
}

pub(crate) fn with_http_route(
    content: &str,
    provider: &str,
    url: &str,
) -> Result<String, Box<dyn Error>> {
    if provider != "openai" {
        let text = with_provider_base_url(content, provider, Some(url))?;
        let mut doc = parse_config(&text)?;
        let table = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
            .and_then(|providers| providers.get_mut(provider))
            .and_then(Item::as_table_like_mut)
            .ok_or("当前提供方配置不存在")?;
        clear_provider_auth(table);
        table.insert("requires_openai_auth", value(true));
        return with_provider_websockets(&doc.to_string(), provider, Some(false));
    }
    let mut doc = parse_config(content)?;
    if doc
        .get("model_providers")
        .and_then(Item::as_table_like)
        .is_some_and(|providers| providers.contains_key(HTTP_ROUTE_PROVIDER_ID))
    {
        return Err("config.toml 已存在 cswitch_local 提供方，请先为该自定义提供方改名".into());
    }
    doc.remove("experimental_bearer_token");
    doc["model_provider"] = value(HTTP_ROUTE_PROVIDER_ID);
    if !doc.contains_key("model_providers") {
        let mut providers = Table::new();
        providers.set_implicit(true);
        doc["model_providers"] = Item::Table(providers);
    }
    let providers = doc["model_providers"]
        .as_table_mut()
        .ok_or("model_providers 不是表")?;
    let mut table = Table::new();
    // Codex does not allow overriding the built-in openai provider. Keep the OpenAI
    // name/auth semantics on a managed provider with an explicit HTTP-only capability.
    table["name"] = value("OpenAI");
    table["base_url"] = value(url);
    table["wire_api"] = value("responses");
    table["requires_openai_auth"] = value(true);
    table["supports_websockets"] = value(false);
    table["supports_standalone_web_search"] = value(true);
    providers[HTTP_ROUTE_PROVIDER_ID] = Item::Table(table);
    Ok(doc.to_string())
}

pub(crate) fn with_native_openai_route(content: &str, url: &str) -> Result<String, Box<dyn Error>> {
    let mut doc = parse_config(content)?;
    doc.remove("experimental_bearer_token");
    doc["openai_base_url"] = value(url);
    Ok(doc.to_string())
}

pub(crate) fn with_provider_websockets(
    content: &str,
    provider: &str,
    enabled: Option<bool>,
) -> Result<String, Box<dyn Error>> {
    let mut doc = parse_config(content)?;
    let table = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.get_mut(provider))
        .and_then(Item::as_table_like_mut)
        .ok_or("当前提供方配置不存在")?;
    if let Some(enabled) = enabled {
        table.insert("supports_websockets", value(enabled));
    } else {
        table.remove("supports_websockets");
    }
    Ok(doc.to_string())
}

pub(crate) fn restore_route_config(
    content: &str,
    route: &crate::profiles::OfficialRoute,
) -> Result<String, Box<dyn Error>> {
    if route.native_openai {
        let restored = restore_auth_fields(
            content,
            "openai",
            route
                .http_transport
                .as_ref()
                .and_then(|transport| transport.previous_auth_fields.as_deref()),
        )?;
        let mut doc = parse_config(&restored)?;
        if let Some(url) = &route.previous_base_url {
            doc["openai_base_url"] = value(url.as_str());
        } else {
            doc.remove("openai_base_url");
        }
        if let Some(original) = route
            .http_transport
            .as_ref()
            .and_then(|transport| transport.previous_model_provider.as_deref())
        {
            doc["model_provider"] = parse_config(original)?["model_provider"].clone();
        } else {
            doc.remove("model_provider");
        }
        return Ok(doc.to_string());
    }
    let text = if (route.http_transport.is_some() && route.config_provider == "openai")
        || provider_base_url(content, &route.config_provider)? == route.previous_base_url
    {
        content.to_string()
    } else {
        with_provider_base_url(
            content,
            &route.config_provider,
            route.previous_base_url.as_deref(),
        )?
    };
    let Some(transport) = &route.http_transport else {
        return Ok(text);
    };
    let text = restore_auth_fields(
        &text,
        &route.config_provider,
        transport.previous_auth_fields.as_deref(),
    )?;
    if route.config_provider != "openai" {
        return with_provider_websockets(
            &text,
            &route.config_provider,
            transport.previous_websockets,
        );
    }
    let mut doc = parse_config(&text)?;
    if let Some(original) = &transport.previous_model_provider {
        doc["model_provider"] = parse_config(original)?["model_provider"].clone();
    } else {
        doc.remove("model_provider");
    }
    if let Some(providers) = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
    {
        providers.remove(HTTP_ROUTE_PROVIDER_ID);
        if providers.is_empty() {
            doc.remove("model_providers");
        }
    }
    Ok(doc.to_string())
}

pub(crate) fn build_custom_auth(api_key: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let api_key = validate_api_key(api_key)?;
    Ok(serde_json::to_vec_pretty(&json!({
        "OPENAI_API_KEY": api_key,
    }))?)
}

// Store ownership in a comment alongside the catalog path. Codex ignores TOML comments.
const CATALOG_COMMENT: &str = "# CSwitch catalog: ";

type CatalogState = (String, Option<String>);

pub(crate) fn catalog_state(doc: &DocumentMut) -> Result<Option<CatalogState>, Box<dyn Error>> {
    if let Some(marker) = doc.get("cswitch_model_catalog")
        && let Some(path) = marker.get("managed").and_then(Item::as_str)
    {
        let previous = marker
            .get("previous")
            .and_then(Item::as_str)
            .map(str::to_owned);
        return Ok(Some((path.to_owned(), previous)));
    }
    let state = doc
        .get("model_catalog_json")
        .and_then(Item::as_value)
        .and_then(|v| v.decor().suffix())
        .and_then(|s| s.as_str())
        .and_then(|s| s.trim().strip_prefix(CATALOG_COMMENT));
    Ok(state.map(serde_json::from_str).transpose()?)
}

pub(crate) fn with_model_catalog(
    content: &str,
    path: Option<&std::path::Path>,
) -> Result<String, Box<dyn Error>> {
    set_model_catalog(content, path, false)
}

// Only an explicit model refresh may repair a legacy picker value of `none`.
// Switching accounts, providers or routes must preserve even this choice.
pub(crate) fn with_refreshed_model_catalog(
    content: &str,
    path: Option<&std::path::Path>,
) -> Result<String, Box<dyn Error>> {
    set_model_catalog(content, path, true)
}

fn set_model_catalog(
    content: &str,
    path: Option<&std::path::Path>,
    repair_unsupported_none: bool,
) -> Result<String, Box<dyn Error>> {
    let mut doc = parse_config(content)?;
    let state = catalog_state(&doc)?;
    if path.is_none()
        && state.is_none()
        && !doc.contains_key("cswitch_model_catalog")
        && !doc.contains_key(LEGACY_RESPONSE_STORAGE)
    {
        // An account-only change must leave an unmanaged config byte-for-byte intact.
        return Ok(content.to_owned());
    }
    doc.remove(LEGACY_RESPONSE_STORAGE);
    doc.remove("cswitch_model_catalog");
    if let Some((managed, previous)) = state {
        if doc.get("model_catalog_json").and_then(Item::as_str) == Some(managed.as_str()) {
            if let Some(previous) = previous {
                doc["model_catalog_json"] = value(previous);
            } else {
                doc.remove("model_catalog_json");
            }
        } else if let Some(v) = doc
            .get_mut("model_catalog_json")
            .and_then(Item::as_value_mut)
            && v.decor()
                .suffix()
                .and_then(|s| s.as_str())
                .is_some_and(|s| s.trim().starts_with(CATALOG_COMMENT))
        {
            v.decor_mut().set_suffix("");
        }
    }
    if let Some(path) = path {
        if repair_unsupported_none
            && doc.get("model_reasoning_effort").and_then(Item::as_str) == Some("none")
            && let Some(slug) = doc.get("model").and_then(Item::as_str)
            && let Some(default) = crate::model_catalog::default_for_unsupported_none(path, slug)?
        {
            let effort = &mut doc["model_reasoning_effort"];
            let mut replacement = toml_edit::Value::from(default);
            if let Some(previous) = effort.as_value() {
                *replacement.decor_mut() = previous.decor().clone();
            }
            *effort = Item::Value(replacement);
        }
        let path = path.to_str().ok_or("模型目录路径不是 UTF-8")?;
        let previous = doc.get("model_catalog_json").and_then(Item::as_str);
        let state = serde_json::to_string(&(path, previous))?;
        let mut catalog = toml_edit::Value::from(path);
        catalog
            .decor_mut()
            .set_suffix(format!(" {CATALOG_COMMENT}{state}"));
        doc["model_catalog_json"] = Item::Value(catalog);
    }
    Ok(doc.to_string())
}

// Only the official model and connection belong to the snapshot. Starting with the
// live document also preserves deletions and settings introduced by newer clients.
pub(crate) fn restore_official_snapshot(live: &str, saved: &str) -> Result<String, Box<dyn Error>> {
    let mut restored = parse_config(live)?;
    let official = parse_config(saved)?;
    // Older, partial provider configs can omit the desktop preferences entirely.
    // A complete managed config is authoritative, including an absent desktop table.
    if custom_provider(&restored).is_none()
        && catalog_state(&restored)?.is_none()
        && let Some(defaults) = official.get("desktop").and_then(Item::as_table_like)
    {
        for (key, setting) in defaults.iter() {
            if matches!(
                key,
                "enabled-reasoning-efforts" | "show-ultra-in-model-picker-slider"
            ) || setting.is_table_like()
                || restored
                    .get("desktop")
                    .and_then(|table| table.get(key))
                    .is_some()
            {
                continue;
            }
            let desktop = restored
                .entry("desktop")
                .or_insert(Item::Table(Table::new()));
            normalize_table(desktop);
            desktop
                .as_table_mut()
                .ok_or("desktop 配置不是表")?
                .insert(key, setting.clone());
        }
    }
    if restored.get("model_provider").and_then(Item::as_str) == Some(CUSTOM_PROVIDER_ID) {
        // CSwitch replaces only this entry. Other user-defined providers stay live.
        if let Some(provider) = custom_provider(&official) {
            let providers = restored
                .entry("model_providers")
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .ok_or("model_providers 不是表")?;
            providers[CUSTOM_PROVIDER_ID] = Item::Table(provider.clone());
        } else if let Some(providers) = restored
            .get_mut("model_providers")
            .and_then(Item::as_table_mut)
        {
            providers.remove(CUSTOM_PROVIDER_ID);
            if providers.is_empty() {
                restored.remove("model_providers");
            }
        }
    }
    for key in [
        "model",
        "model_provider",
        "openai_base_url",
        "experimental_bearer_token",
    ] {
        if let Some(setting) = official.get(key) {
            restored[key] = setting.clone();
        } else {
            restored.remove(key);
        }
    }
    // The live ownership marker records the user's last catalog. A manually
    // replaced or removed pointer takes precedence over the old official snapshot.
    with_model_catalog(&restored.to_string(), None)
}

pub(crate) fn build_official_config(original: &str) -> Result<String, Box<dyn Error>> {
    let mut document = parse_config(&with_model_catalog(original, None)?)?;
    document.remove("model_provider");
    document.remove("experimental_bearer_token");
    if let Some(providers) = document
        .get_mut("model_providers")
        .and_then(Item::as_table_mut)
        && let Some(provider) = providers
            .get_mut(CUSTOM_PROVIDER_ID)
            .and_then(Item::as_table_mut)
    {
        provider.remove("experimental_bearer_token");
    }
    Ok(document.to_string())
}

pub(crate) fn parse_config(content: &str) -> Result<DocumentMut, Box<dyn Error>> {
    let content = content.trim_start_matches('\u{feff}');
    if content.trim().is_empty() {
        Ok(DocumentMut::new())
    } else {
        let mut document = content.parse::<DocumentMut>()?;
        if let Some(item) = document.get_mut("model_providers") {
            normalize_table(item);
            if let Some(providers) = item.as_table_mut()
                && let Some(custom) = providers.get_mut(CUSTOM_PROVIDER_ID)
            {
                normalize_table(custom);
            }
        }
        Ok(document)
    }
}

fn normalize_table(item: &mut Item) {
    if let Item::Value(toml_edit::Value::InlineTable(inline)) = item {
        *item = Item::Table(inline.clone().into_table());
    }
}

pub(crate) fn is_official_config(content: &str) -> Result<bool, Box<dyn Error>> {
    let document = parse_config(content)?;
    Ok(document
        .get("model_provider")
        .and_then(Item::as_str)
        .is_none_or(|provider| provider == OFFICIAL_PROVIDER_ID))
}

pub(crate) fn custom_provider(document: &DocumentMut) -> Option<&Table> {
    document
        .get("model_providers")
        .and_then(Item::as_table)
        .and_then(|providers| providers.get(CUSTOM_PROVIDER_ID))
        .and_then(Item::as_table)
}

pub(crate) fn custom_bearer_token(document: &DocumentMut) -> Option<&str> {
    custom_provider(document)
        .and_then(|provider| provider.get("experimental_bearer_token"))
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

pub(crate) fn verify_provider_content(
    config: &[u8],
    auth: &[u8],
    expected_name: &str,
    expected_url: &str,
) -> Result<(), Box<dyn Error>> {
    let content = std::str::from_utf8(config)?;
    let document = parse_config(content)?;
    let provider = custom_provider(&document).ok_or("写入后的 custom 提供方不存在")?;
    let expected_key = api_key_from_auth(auth)?.ok_or("供应商缺少 API Key")?;
    let auth: Value = serde_json::from_slice(auth)?;
    let auth_has_only_api_key = auth.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("OPENAI_API_KEY")
                .and_then(Value::as_str)
                .is_some_and(|key| !key.trim().is_empty())
    });
    let valid = document.get("model_provider").and_then(Item::as_str) == Some(CUSTOM_PROVIDER_ID)
        && provider.get("name").and_then(Item::as_str) == Some(expected_name)
        && provider.get("base_url").and_then(Item::as_str) == Some(expected_url)
        && provider.get("wire_api").and_then(Item::as_str) == Some("responses")
        && provider.get("requires_openai_auth").and_then(Item::as_bool) == Some(true)
        && ["env_key", "auth", "aws"]
            .iter()
            .all(|field| !provider.contains_key(field))
        && provider
            .get("experimental_bearer_token")
            .is_none_or(|token| token.as_str() == Some(expected_key.as_str()))
        && auth_has_only_api_key;
    if !valid {
        return Err("配置写入后的验证未通过".into());
    }
    Ok(())
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    #[test]
    fn official_switch_preserves_user_catalog_even_inside_profile_storage() {
        let original = "model_provider = 'custom'\nmodel_catalog_json = '/home/user/.codex/cswitch-profiles/providers/saved/models-user.json'\n";
        let updated = build_official_config(original).unwrap();
        assert_eq!(
            parse_config(&updated).unwrap()["model_catalog_json"].as_str(),
            parse_config(original).unwrap()["model_catalog_json"].as_str()
        );
    }
    #[test]
    fn preserves_bom_and_inline_provider_settings() {
        let source = "\u{feff}model_providers = { custom = { name = 'old', request_max_retries = 9 }, other = { name = 'other' } }\n";
        let updated =
            build_provider_config(source, "new", "http://localhost", "fixture-key").unwrap();
        let document = parse_config(&updated).unwrap();
        assert_eq!(
            document["model_providers"]["custom"]["request_max_retries"].as_integer(),
            Some(9)
        );
        assert!(document["model_providers"].get("other").is_some());
    }
}

#[cfg(test)]
mod managed_catalog_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn provider_and_official_snapshots_follow_live_effort_in_both_directions() {
        let original = "model='official'\nmodel_reasoning_effort='medium'\n[desktop]\nkeep=true\n";
        let old_provider = "model_provider='custom'\nmodel_reasoning_effort='low'\n[model_providers.custom]\nname='old'\n";
        let mut live = original.to_string();
        for level in ["ultra", "high", "max", "none", "xhigh", "low"] {
            let mut doc = parse_config(&live).unwrap();
            doc["model_reasoning_effort"] = value(level);
            let custom = build_provider_config_from_snapshot(
                &doc.to_string(),
                old_provider,
                "first",
                "https://first.example",
                "fixture",
            )
            .unwrap();
            let second = build_provider_config_from_snapshot(
                &custom,
                old_provider,
                "second",
                "https://second.example",
                "fixture",
            )
            .unwrap();
            live = restore_official_snapshot(&second, original).unwrap();
            for text in [&custom, &second, &live] {
                let doc = parse_config(text).unwrap();
                assert_eq!(doc["model_reasoning_effort"].as_str(), Some(level));
                assert_eq!(doc["desktop"]["keep"].as_bool(), Some(true));
            }
        }
    }

    #[test]
    fn resetting_effort_and_picker_options_does_not_resurrect_saved_preferences() {
        let saved = "model_reasoning_effort='ultra'\n[desktop]\nkeep=true\nenabled-reasoning-efforts=['ultra']\nshow-ultra-in-model-picker-slider=true\n";
        let restored = restore_official_snapshot("model_provider='custom'\n", saved).unwrap();
        let doc = parse_config(&restored).unwrap();
        assert!(!doc.contains_key("model_reasoning_effort"));
        assert_eq!(doc["desktop"]["keep"].as_bool(), Some(true));
        assert!(doc["desktop"].get("enabled-reasoning-efforts").is_none());
        assert!(
            doc["desktop"]
                .get("show-ultra-in-model-picker-slider")
                .is_none()
        );
    }

    #[test]
    fn restores_only_official_connection_and_model_over_live_preferences() {
        let saved = r#"model = 'official'
model_provider = 'openai'
openai_base_url = 'https://official.test/v1'
model_catalog_json = 'stale.json'
model_reasoning_effort = 'low'
[agents.old]
description = 'deleted'
[features]
multi_agent = false
[mcp_servers.old]
command = 'deleted'
[model_providers.custom]
name = 'original custom'
[model_providers.removed]
name = 'removed'
[desktop]
localeOverride = 'old'
show-ultra-in-model-picker-slider = true
"#;
        let live = r#"model = 'third-party'
model_provider = 'custom'
model_catalog_json = 'user.json'
model_reasoning_effort = 'ultra'
model_verbosity = 'high'
desktop = { localeOverride = 'new', future_setting = true }
[agents.reviewer]
description = 'live' # user note
[features]
multi_agent = true
[plugins.example]
enabled = true
[[hooks.Stop]]
matcher = 'live'
[projects.'new-project']
trust_level = 'trusted'
[model_providers.custom]
name = 'switched'
[model_providers.personal]
name = 'added'
"#;
        let managed = with_model_catalog(live, Some(Path::new("managed.json"))).unwrap();
        let text = restore_official_snapshot(&managed, saved).unwrap();
        let doc = parse_config(&text).unwrap();
        assert_eq!(doc["model"].as_str(), Some("official"));
        assert_eq!(doc["model_provider"].as_str(), Some("openai"));
        assert_eq!(
            doc["openai_base_url"].as_str(),
            Some("https://official.test/v1")
        );
        assert_eq!(doc["model_catalog_json"].as_str(), Some("user.json"));
        assert!(catalog_state(&doc).unwrap().is_none());
        assert_eq!(doc["model_reasoning_effort"].as_str(), Some("ultra"));
        assert_eq!(doc["model_verbosity"].as_str(), Some("high"));
        assert_eq!(doc["desktop"]["localeOverride"].as_str(), Some("new"));
        assert_eq!(doc["desktop"]["future_setting"].as_bool(), Some(true));
        assert!(
            doc["desktop"]
                .get("show-ultra-in-model-picker-slider")
                .is_none()
        );
        assert_eq!(
            doc["agents"]["reviewer"]["description"].as_str(),
            Some("live")
        );
        assert!(text.contains("# user note"));
        assert!(doc["agents"].get("old").is_none());
        assert!(doc.get("mcp_servers").is_none());
        assert_eq!(doc["features"]["multi_agent"].as_bool(), Some(true));
        assert_eq!(doc["plugins"]["example"]["enabled"].as_bool(), Some(true));
        assert_eq!(doc["hooks"]["Stop"][0]["matcher"].as_str(), Some("live"));
        assert_eq!(
            doc["projects"]["new-project"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            doc["model_providers"]["custom"]["name"].as_str(),
            Some("original custom")
        );
        assert_eq!(
            doc["model_providers"]["personal"]["name"].as_str(),
            Some("added")
        );
        assert!(doc["model_providers"].get("removed").is_none());
    }

    #[test]
    fn restores_external_catalog_edits_and_respects_deleted_sections() {
        let saved = "model_catalog_json='old.json'\n[desktop]\nlocaleOverride='old'\n[agents]\nmax_threads=4\n[features]\nmulti_agent=true\n";
        let live = "model_provider='custom'\n[model_providers.custom]\nname='provider'\n[mcp_servers.new]\ncommand='new'\n";
        for (prefix, expected) in [
            ("", None),
            (
                "model_catalog_json='external.json'\n",
                Some("external.json"),
            ),
        ] {
            let text = restore_official_snapshot(&format!("{prefix}{live}"), saved).unwrap();
            let doc = parse_config(&text).unwrap();
            for key in [
                "desktop",
                "agents",
                "features",
                "model_provider",
                "model_providers",
            ] {
                assert!(!doc.contains_key(key), "{key} was restored");
            }
            assert_eq!(
                doc.get("model_catalog_json").and_then(Item::as_str),
                expected
            );
            assert_eq!(doc["mcp_servers"]["new"]["command"].as_str(), Some("new"));
        }
    }

    #[test]
    fn only_replaces_none_with_an_explicit_supported_default_for_the_selected_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        std::fs::write(&path, r#"{"models":[
            {"slug":"new", "default_reasoning_level":"medium", "supported_reasoning_levels":[{"effort":"medium"},{"effort":"high"}]},
            {"slug":"optional", "default_reasoning_level":"low", "supported_reasoning_levels":[{"effort":"none"},{"effort":"low"}]},
            {"slug":"incomplete", "default_reasoning_level":"medium", "supported_reasoning_levels":[{"effort":"high"}]},
            {"slug":"unknown", "supported_reasoning_levels":[]}
        ]}"#).unwrap();
        for (slug, before, after) in [
            ("new", "none", "medium"),
            ("new", "high", "high"),
            ("new-alias", "none", "none"),
            ("optional", "none", "none"),
            ("incomplete", "none", "none"),
            ("unknown", "none", "none"),
        ] {
            let initial = format!("model='{slug}'\nmodel_reasoning_effort='{before}' # keep\n");
            let switched = with_model_catalog(&initial, Some(&path)).unwrap();
            assert_eq!(
                parse_config(&switched).unwrap()["model_reasoning_effort"].as_str(),
                Some(before)
            );
            let result = with_refreshed_model_catalog(&initial, Some(&path)).unwrap();
            assert_eq!(
                parse_config(&result).unwrap()["model_reasoning_effort"].as_str(),
                Some(after)
            );
            assert!(result.contains("# keep"));
            assert_eq!(
                with_refreshed_model_catalog(&result, Some(&path)).unwrap(),
                result
            );
        }
        let result = with_model_catalog("model='new'\n", Some(&path)).unwrap();
        assert!(!result.contains("model_reasoning_effort"));
    }

    #[test]
    fn restores_user_catalog_and_preserves_external_edits() {
        let original = "model_catalog_json='/user/models.json'\nmodel='keep'\n";
        let first = with_model_catalog(original, Some(Path::new("/managed/a.json"))).unwrap();
        assert!(!first.contains("cswitch_model_catalog"));
        let legacy = "model_catalog_json='/managed/a.json'\nmodel='keep'\n[cswitch_model_catalog]\nmanaged='/managed/a.json'\nprevious='/user/models.json'\n";
        assert_eq!(
            with_model_catalog(legacy, Some(Path::new("/managed/a.json"))).unwrap(),
            first
        );
        let second = with_model_catalog(&first, Some(Path::new("/managed/b.json"))).unwrap();
        let restored = parse_config(&build_official_config(&second).unwrap()).unwrap();
        assert_eq!(
            restored["model_catalog_json"].as_str(),
            Some("/user/models.json")
        );
        assert_eq!(restored["model"].as_str(), Some("keep"));
        assert!(!restored.contains_key("cswitch_model_catalog"));
        let mut external = parse_config(&second).unwrap();
        external["model_catalog_json"] = value("/external/models.json");
        let restored =
            parse_config(&with_model_catalog(&external.to_string(), None).unwrap()).unwrap();
        assert_eq!(
            restored["model_catalog_json"].as_str(),
            Some("/external/models.json")
        );
    }
}
