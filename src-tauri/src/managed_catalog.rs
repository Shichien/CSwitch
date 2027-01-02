//! Explicit, offline refresh of the currently managed Codex catalog. Never load a
//! ProviderProfile here: it includes credentials and a separate config snapshot.
use super::{
    GENERATIONS_DIR, PROVIDERS_DIR, ProfileStore, ProviderRecord, atomic_write_checked,
    catalog_preferences, publish_catalog, validate_generation, validate_provider_id,
};
use crate::{app, config, gateway, operation_lock, provider_sync, upstream};
use std::{
    error::Error,
    fs, io,
    path::{Component, Path},
};
use toml_edit::{Document, DocumentMut, Item};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, PartialEq)]
enum Refresh {
    Skipped,
    Unchanged,
    Updated,
}

pub(crate) fn run(home: &Path) -> Result<()> {
    let message = match refresh(home)? {
        Refresh::Skipped => "当前没有可确认归属的受管模型目录，已保留原配置。",
        Refresh::Unchanged => "当前受管模型目录已是最新。",
        Refresh::Updated => "已离线更新受管模型目录。重新打开 Codex 后加载新目录。",
    };
    println!("{message}");
    Ok(())
}

fn refresh(home: &Path) -> Result<Refresh> {
    refresh_before_commit(home, || Ok(()))
}

fn refresh_before_commit(
    home: &Path,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<Refresh> {
    let path = home.join("config.toml");
    if !regular_file(home, &path)? {
        return Ok(Refresh::Skipped);
    }
    let _operation = operation_lock::acquire(home)?;
    let _sync = provider_sync::lock_for_catalog_update(home)?;
    if !regular_file(home, &path)? {
        return Ok(Refresh::Skipped);
    }
    let original = fs::read_to_string(&path)?;
    let doc = config::parse_config(&original).map_err(|_| "config.toml 格式无效")?;
    let Some((managed, previous)) = config::catalog_state(&doc)? else {
        return Ok(Refresh::Skipped);
    };
    if doc.get("model_catalog_json").and_then(Item::as_str) != Some(managed.as_str()) {
        return Ok(Refresh::Skipped);
    }
    let store = ProfileStore::new(home);
    let load = || source(home, &store, &original, &doc, Path::new(&managed));
    let Some(input) = load()? else {
        return Ok(Refresh::Skipped);
    };
    let (new_path, bytes) = store.render_catalog(
        &input.record,
        &input.saved,
        input.cache.as_deref(),
        &catalog_preferences(original.as_bytes(), Some(&input.record))?,
    )?;
    if input.live == bytes {
        // Saving provider settings can advance the registry without changing the
        // catalog. Keep the old generation pinned while its content still fits.
        return Ok(Refresh::Unchanged);
    }
    let updated = repoint(&original, &new_path, previous.as_deref())?;
    regular_file(home, &new_path)?;
    publish_catalog(&new_path, &bytes)?;
    atomic_write_checked(&path, updated.as_bytes(), || {
        before_commit()?;
        if !regular_file(home, &path)?
            || load()?.as_ref() != Some(&input)
            || !regular_file(home, &new_path)?
            || fs::read(&new_path)? != bytes
            || fs::read(&path)? != original.as_bytes()
        {
            return Err("配置或目录在刷新期间发生变化，已保留现有配置，请重试".into());
        }
        Ok(())
    })?;
    Ok(Refresh::Updated)
}

// Reject redirected directories and non-regular files, including dangling links.
// An absent optional file is distinct from a path that cannot be inspected safely.
fn regular_file(home: &Path, path: &Path) -> Result<bool> {
    let mut current = home.to_owned();
    let mut parts = path.strip_prefix(home)?.components().peekable();
    loop {
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if parts.peek().is_none() {
            if !meta.is_file() || current.as_os_str() != path.as_os_str() {
                return Err("模型目录路径不是常规文件".into());
            }
            #[cfg(unix)]
            if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                return Err("模型目录路径存在额外的硬链接".into());
            }
            return Ok(true);
        }
        let Some(Component::Normal(part)) = parts.next() else {
            return Err("模型目录路径无效".into());
        };
        if !meta.is_dir() {
            return Err("模型目录包含重定向或无效的上级目录".into());
        }
        current.push(part);
    }
}

#[derive(PartialEq)]
struct Source {
    record: ProviderRecord,
    live: Vec<u8>,
    saved: Vec<u8>,
    cache: Option<Vec<u8>>,
}

fn source(
    home: &Path,
    store: &ProfileStore,
    text: &str,
    doc: &DocumentMut,
    path: &Path,
) -> Result<Option<Source>> {
    // Direct switches save a new generation *after* producing the immutable
    // catalog. The provider must match, but its generation need not be current.
    let rel = path
        .strip_prefix(store.root.join(PROVIDERS_DIR))
        .map_err(|_| "受管模型目录不在供应商目录中")?;
    let parts = rel
        .iter()
        .map(|s| s.to_str().ok_or("目录路径不是 UTF-8"))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let (id, file) = match parts.as_slice() {
        [id, file] => (*id, *file),
        [id, GENERATIONS_DIR, generation, file] => {
            validate_generation(generation)?;
            (*id, *file)
        }
        _ => return Err("受管模型目录层级无效".into()),
    };
    validate_provider_id(id)?;
    if !file
        .strip_prefix("models-")
        .and_then(|v| v.strip_suffix(".json"))
        .is_some_and(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("当前路径不是 CSwitch 生成的不可变模型目录".into());
    }
    if !regular_file(home, path)? || !regular_file(home, &store.registry_path())? {
        return Ok(None);
    }
    let records = store.list_providers()?;
    let mut owners = records.into_iter().filter(|record| record.id == id);
    let Some(record) = owners.next() else {
        return Ok(None);
    };
    if owners.next().is_some()
        || record.id == "openai"
        || !is_active(home, store, text, doc, &record)?
    {
        return Ok(None);
    }
    let Some(file) = record.catalog_file.as_deref() else {
        return Ok(None);
    };
    let saved_path = store.record_dir(&record)?.join(file);
    if !saved_path.starts_with(store.provider_dir(id)) || !regular_file(home, &saved_path)? {
        return Ok(None);
    }
    let cache_path = home.join("models_cache.json");
    Ok(Some(Source {
        record,
        live: fs::read(path)?,
        saved: fs::read(saved_path)?,
        cache: regular_file(home, &cache_path)?
            .then(|| fs::read(cache_path))
            .transpose()?,
    }))
}

fn is_active(
    home: &Path,
    store: &ProfileStore,
    text: &str,
    doc: &DocumentMut,
    record: &ProviderRecord,
) -> Result<bool> {
    if regular_file(home, &store.settings_path())?
        && let Some(route) = store.load_settings()?.official_route
    {
        return Ok(route.provider_id == record.id
            && gateway::route_port(&route.local_base_url).is_ok_and(|port| port != 0)
            && app::verify_route_config(text, &route).is_ok());
    }
    if doc.get("model_provider").and_then(Item::as_str) != Some("custom") {
        return Ok(false);
    }
    let Some(provider) = config::custom_provider(doc) else {
        return Ok(false);
    };
    let Some(url) = provider.get("base_url").and_then(Item::as_str) else {
        return Ok(false);
    };
    if provider.get("name").and_then(Item::as_str) != Some(record.name.as_str())
        || provider.get("wire_api").and_then(Item::as_str) != Some("responses")
        || !config::uses_managed_file_auth(text, "custom")?
    {
        return Ok(false);
    }
    match record.routing_mode.as_str() {
        "direct" if record.protocol == "openai_responses" => {
            let base = match record.inference_endpoint.as_deref() {
                Some(endpoint) => upstream::base_url_for_endpoint(endpoint, &record.protocol)
                    .map_err(|_| "供应商推理接口无效")?,
                None => record.api_url.clone(),
            };
            Ok(base == url && config::normalize_api_url(url).is_ok())
        }
        "local" => local_owner(home, store, url, &record.id),
        _ => Ok(false),
    }
}

// Only read the routing fields. Do not contact the relay or load its control token.
fn local_owner(home: &Path, store: &ProfileStore, url: &str, id: &str) -> Result<bool> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Owner {
        provider_id: String,
        port: u16,
        #[serde(default)]
        resident: bool,
    }
    let port = gateway::route_port(url)?;
    let mut paths = vec![store.root.join("gateway.json")];
    let directory = store.root.join("gateways");
    match fs::symlink_metadata(&directory) {
        Ok(meta) if meta.is_dir() => {
            for entry in fs::read_dir(directory)? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "json")
                    && path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    paths.push(path);
                }
            }
        }
        Ok(_) => return Err("本地路由状态目录无效".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut found = false;
    for path in paths {
        if regular_file(home, &path)? {
            let owner: Owner = serde_json::from_reader(fs::File::open(path)?)?;
            if owner.port == port {
                if owner.resident || owner.provider_id != id {
                    return Ok(false);
                }
                found = true;
            }
        }
    }
    Ok(port != 0 && found)
}

// Edit only the two spans owned by CSwitch. Re-serializing the document would
// also normalize providers, comments, CRLFs and obsolete-but-unrelated keys.
fn repoint(original: &str, path: &Path, previous: Option<&str>) -> Result<String> {
    let path = path.to_str().ok_or("目录路径不是 UTF-8")?;
    let body = original.trim_start_matches('\u{feff}');
    let doc = Document::parse(body).map_err(|_| "无法定位受管模型目录")?;
    let value = doc
        .get("model_catalog_json")
        .and_then(Item::as_value)
        .ok_or("找不到目录设置")?;
    let span = value.span().ok_or("找不到目录位置")?;
    let replacement = toml_edit::Value::from(path).to_string();
    let mut updated = body.to_owned();
    let suffix = value.decor().suffix().and_then(|v| v.span());
    if let Some(legacy) = doc.get("cswitch_model_catalog") {
        if suffix.is_some_and(|s| body[s].contains("# CSwitch catalog:")) {
            return Err("发现冲突的模型目录标记".into());
        }
        let marker = legacy
            .get("managed")
            .and_then(Item::span)
            .ok_or("旧模型目录标记无效")?;
        let mut ranges = [span, marker];
        ranges.sort_by_key(|s| std::cmp::Reverse(s.start));
        for range in ranges {
            updated.replace_range(range, &replacement);
        }
    } else {
        let marker = suffix.ok_or("缺少目录归属标记")?;
        let json = serde_json::to_string(&(path, previous))?;
        updated.replace_range(marker, &format!(" # CSwitch catalog: {json}"));
        updated.replace_range(span, &replacement);
    }
    updated.insert_str(0, &original[..original.len() - body.len()]);
    let check = config::parse_config(&updated).map_err(|_| "更新后的目录配置无效")?;
    if check.get("model_catalog_json").and_then(Item::as_str) != Some(path)
        || config::catalog_state(&check)? != Some((path.to_owned(), previous.map(str::to_owned)))
    {
        return Err("更新后的目录归属校验失败".into());
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{AppSettings, OfficialRoute, ProviderRegistry};
    use std::path::PathBuf;
    use tempfile::tempdir;

    const SAVED: &[u8] = br#"{"models":[{"slug":"fixture"}]}"#;
    const PREVIOUS: &str = "local custom.json";

    // Model-only fixture. No live or saved auth, provider configs or gateway processes.
    fn fixture(home: &Path) -> (ProfileStore, ProviderRecord, PathBuf, String) {
        let store = ProfileStore::new(home);
        let record = ProviderRecord {
            id: "provider-test".into(),
            name: "Demo".into(),
            api_url: "https://fixture.invalid".into(),
            catalog_file: Some("models-current.json".into()),
            model_count: 1,
            protocol: "openai_responses".into(),
            routing_mode: "direct".into(),
            inference_endpoint: Some("https://fixture.invalid/v1/responses".into()),
            created_at: String::new(),
            updated_at: String::new(),
            generation: Some("generation-new".into()),
        };
        store
            .save_registry(&ProviderRegistry {
                version: 1,
                providers: vec![record.clone()],
            })
            .unwrap();
        let directory = store.record_dir(&record).unwrap();
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("models-current.json"), SAVED).unwrap();
        let old = directory
            .parent()
            .unwrap()
            .join("generation-old")
            .join(format!("models-{}.json", "a".repeat(64)));
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, SAVED).unwrap();
        let text = format!(
            "\u{feff}# fixture\r\nmodel_provider = 'custom'\r\nmodel_context_window = 131072\r\ndisable_response_storage = true\r\nmodel_reasoning_effort = 'none' # preserve\r\nmodel_catalog_json = {} # CSwitch catalog: {}\r\nmodel_providers={{custom={{name='Demo',wire_api='responses',base_url='https://fixture.invalid/v1',requires_openai_auth=true}}}}\r\n[desktop]\r\nkeep=true",
            toml_edit::Value::from(old.to_str().unwrap()),
            serde_json::to_string(&(&old, PREVIOUS)).unwrap()
        );
        fs::write(home.join("config.toml"), &text).unwrap();
        (store, record, old, text)
    }

    #[test]
    fn offline_refresh_crosses_generations_without_auth_and_preserves_other_bytes() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let (store, record, old, text) = fixture(home);
        let cache = br#"{"models":[{"slug":"fixture","input_modalities":["text","image"]}]}"#;
        fs::write(home.join("models_cache.json"), cache).unwrap();
        let registry = fs::read(store.registry_path()).unwrap();
        assert_eq!(refresh(home).unwrap(), Refresh::Updated);
        let current = fs::read_to_string(home.join("config.toml")).unwrap();
        let doc = config::parse_config(&current).unwrap();
        let (path, previous) = config::catalog_state(&doc).unwrap().unwrap();
        assert_eq!(previous.as_deref(), Some(PREVIOUS));
        let new = Path::new(&path);
        assert_eq!(new.parent().unwrap(), store.record_dir(&record).unwrap());
        assert_eq!(
            current,
            text.replace(
                &toml_edit::Value::from(old.to_str().unwrap()).to_string(),
                &toml_edit::Value::from(path.as_str()).to_string()
            )
            .replace(
                &serde_json::to_string(&old).unwrap(),
                &serde_json::to_string(new).unwrap()
            )
        );
        assert_eq!(
            fs::read(new).unwrap(),
            crate::model_catalog::codex_catalog_with_context(
                SAVED,
                Some(cache),
                &record.protocol,
                &catalog_preferences(b"model_context_window=131072", None).unwrap()
            )
            .unwrap()
        );
        assert_eq!(
            store.codex_catalog_path(&record.id).unwrap().as_deref(),
            Some(new)
        );
        assert_eq!(fs::read(&old).unwrap(), SAVED);
        assert_eq!(fs::read(store.registry_path()).unwrap(), registry);
        assert_eq!(refresh(home).unwrap(), Refresh::Unchanged);
        assert_eq!(
            fs::read_to_string(home.join("config.toml")).unwrap(),
            current
        );
        assert!(!home.join("auth.json").exists());
        assert!(!store.settings_path().exists());
        assert!(!home.join("cswitch-backups").exists());
    }

    #[test]
    fn resident_route_requires_matching_owner_and_preserves_settings() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let (store, record, _, original) = fixture(home);
        let text = original.replace(
            "model_provider = 'custom'",
            "openai_base_url = 'http://127.0.0.1:3333/v1'",
        );
        fs::write(home.join("config.toml"), &text).unwrap();
        assert_eq!(refresh(home).unwrap(), Refresh::Skipped);
        let mut settings = AppSettings {
            keep_official_auth: true,
            official_route: Some(OfficialRoute {
                provider_id: "another".into(),
                config_provider: "openai".into(),
                previous_base_url: None,
                local_base_url: gateway::local_base_url(3333),
                resident: true,
                direct_provider_id: None,
                http_transport: None,
                native_openai: true,
            }),
        };
        store.save_settings(&settings).unwrap();
        assert_eq!(refresh(home).unwrap(), Refresh::Skipped);
        settings.official_route.as_mut().unwrap().provider_id = record.id;
        store.save_settings(&settings).unwrap();
        let saved = fs::read(store.settings_path()).unwrap();
        assert_eq!(refresh(home).unwrap(), Refresh::Updated);
        assert_eq!(fs::read(store.settings_path()).unwrap(), saved);
    }

    #[test]
    fn local_conversion_checks_gateway_port_and_provider_without_a_live_server() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let (store, mut record, _, text) = fixture(home);
        record.protocol = "openai_chat".into();
        record.routing_mode = "local".into();
        record.inference_endpoint = Some("https://fixture.invalid/v1/chat/completions".into());
        store
            .save_registry(&ProviderRegistry {
                version: 1,
                providers: vec![record],
            })
            .unwrap();
        let text = text.replace("https://fixture.invalid/v1", "http://127.0.0.1:3344/v1");
        fs::write(home.join("config.toml"), &text).unwrap();
        let state = store.root.join("gateway.json");
        for (provider, port) in [("other", 3344), ("provider-test", 3345)] {
            fs::write(
                &state,
                serde_json::json!({"providerId":provider,"port":port}).to_string(),
            )
            .unwrap();
            assert_eq!(refresh(home).unwrap(), Refresh::Skipped);
        }
        let original = br#"{"providerId":"provider-test","port":3344}"#;
        fs::write(&state, original).unwrap();
        assert_eq!(refresh(home).unwrap(), Refresh::Updated);
        assert_eq!(fs::read(state).unwrap(), original);
    }

    #[test]
    fn conflicting_immutable_target_or_invalid_catalog_path_never_replaces_data() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let (store, record, old, text) = fixture(home);
        let config = home.join("config.toml");
        let target = store
            .render_catalog(
                &record,
                SAVED,
                None,
                &catalog_preferences(b"model_context_window=131072", None).unwrap(),
            )
            .unwrap()
            .0;
        fs::write(&target, b"another writer").unwrap();
        assert!(refresh(home).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"another writer");
        assert_eq!(fs::read_to_string(&config).unwrap(), text);
        let invalid = text.replace(
            old.file_name().unwrap().to_str().unwrap(),
            "models-current.json",
        );
        fs::write(&config, &invalid).unwrap();
        assert!(refresh(home).is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), invalid);
        assert_eq!(fs::read(old).unwrap(), SAVED);
    }

    #[test]
    fn skips_overrides_unknown_owners_and_unfinished_transactions() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let (store, record, old, text) = fixture(home);
        let config = home.join("config.toml");
        for changed in [
            text.replacen(
                &toml_edit::Value::from(old.to_str().unwrap()).to_string(),
                "'user.json'",
                1,
            ),
            text.replace("# CSwitch catalog:", "# user's original:"),
            text.replace("'Demo'", "'Someone else'"),
            text.replace("fixture.invalid", "different.invalid"),
            text.replace("provider-test", "provider-other"),
        ] {
            fs::write(&config, &changed).unwrap();
            assert_eq!(refresh(home).unwrap(), Refresh::Skipped);
            assert_eq!(fs::read_to_string(&config).unwrap(), changed);
        }
        fs::write(&config, &text).unwrap();
        for name in ["qpp-sync-transaction.json", "cswitch-sync-transaction.json"] {
            let journal = home.join(name);
            fs::write(&journal, "do not recover").unwrap();
            assert!(refresh(home).is_err());
            assert_eq!(fs::read_to_string(&journal).unwrap(), "do not recover");
            fs::remove_file(journal).unwrap();
        }
        assert_eq!(fs::read_to_string(config).unwrap(), text);
        assert_eq!(
            fs::read_dir(store.record_dir(&record).unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn legacy_marker_and_external_edit_are_preserved() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let (_, _, old, text) = fixture(home);
        let config = home.join("config.toml");
        let text = text.replace(
            &format!(
                " # CSwitch catalog: {}",
                serde_json::to_string(&(&old, PREVIOUS)).unwrap()
            ),
            " # keep",
        ) + &format!(
            "\r\n[cswitch_model_catalog]\r\nmanaged = {}\r\nprevious = '{PREVIOUS}'",
            toml_edit::Value::from(old.to_str().unwrap())
        );
        fs::write(&config, &text).unwrap();
        let edit = format!("{text}\r\n# external edit");
        assert!(
            refresh_before_commit(home, || {
                fs::write(&config, &edit)?;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), edit);
        assert_eq!(refresh(home).unwrap(), Refresh::Updated);
        let updated = fs::read_to_string(config).unwrap();
        assert!(updated.contains(" # keep\r\n"));
        assert!(updated.ends_with("# external edit"));
        let doc = config::parse_config(&updated).unwrap();
        let (managed, previous) = config::catalog_state(&doc).unwrap().unwrap();
        assert_eq!(doc["model_catalog_json"].as_str(), Some(managed.as_str()));
        assert_ne!(Path::new(&managed), old);
        assert_eq!(previous.as_deref(), Some(PREVIOUS));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_model_sources_and_target_config() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let (store, record, old, text) = fixture(home);
        let config = home.join("config.toml");
        for path in [
            old,
            store
                .record_dir(&record)
                .unwrap()
                .join("models-current.json"),
            config.clone(),
        ] {
            let dest = home.join("external");
            fs::rename(&path, &dest).unwrap();
            symlink(&dest, &path).unwrap();
            assert!(refresh(home).is_err());
            fs::remove_file(&path).unwrap();
            fs::rename(&dest, &path).unwrap();
            assert_eq!(fs::read_to_string(&config).unwrap(), text);
        }
    }

    #[test]
    fn standalone_search_opt_in_is_specific_to_the_selected_endpoint() {
        let private = tempdir().unwrap();
        let (_, record, _, _) = fixture(private.path());
        let conf = "[model_providers.custom]\nname='Demo'\nbase_url='https://fixture.invalid/v1'\nsupports_standalone_web_search=true\n";
        assert!(
            catalog_preferences(conf.as_bytes(), Some(&record))
                .unwrap()
                .lite_preserves_search
        );
        assert!(
            !catalog_preferences(
                conf.replace("fixture.invalid", "other.invalid").as_bytes(),
                Some(&record)
            )
            .unwrap()
            .lite_preserves_search
        );
        assert!(
            catalog_preferences(b"web_search='disabled'", None)
                .unwrap()
                .lite_preserves_search
        );
        assert!(
            !catalog_preferences(b"web_search='live'", None)
                .unwrap()
                .lite_preserves_search
        );
    }

    #[test]
    fn only_positive_integer_windows_are_forwarded() {
        assert_eq!(
            catalog_preferences(b"model_context_window=100000", None)
                .unwrap()
                .context_window,
            Some(100000)
        );
        for value in ["0", "-1", "'100000'", "false"] {
            assert_eq!(
                catalog_preferences(format!("model_context_window={value}").as_bytes(), None)
                    .unwrap()
                    .context_window,
                None
            );
        }
    }
}
