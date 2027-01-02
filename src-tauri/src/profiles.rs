use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "managed_catalog.rs"]
pub(crate) mod managed_catalog;

const PROFILE_DIR: &str = "cswitch-profiles";
const LEGACY_PROFILE_DIR: &str = "qpp-profiles";
const PROVIDERS_FILE: &str = "providers.json";
const CATALOG_ARCHIVE: &str = ".catalog-archive";
const PROVIDERS_DIR: &str = "providers";
const SETTINGS_FILE: &str = "settings.json";
const CURRENT_FILE: &str = "current";
const GENERATIONS_DIR: &str = "generations";
const EMPTY_GENERATION: &str = "none";
static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(1);

pub struct OfficialProfile {
    pub auth: Vec<u8>,
    pub config: Vec<u8>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default)]
    pub keep_official_auth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_route: Option<OfficialRoute>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OfficialRoute {
    pub provider_id: String,
    pub config_provider: String,
    pub previous_base_url: Option<String>,
    pub local_base_url: String,
    #[serde(default)]
    pub resident: bool,
    #[serde(default)]
    pub direct_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_transport: Option<RouteHttpTransport>,
    #[serde(default)]
    pub native_openai: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RouteHttpTransport {
    pub previous_model_provider: Option<String>,
    pub previous_websockets: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_auth_fields: Option<String>,
}

impl OfficialRoute {
    pub fn active_config_provider(&self) -> &str {
        if self.http_transport.is_some() && self.config_provider == "openai" && !self.native_openai
        {
            crate::config::HTTP_ROUTE_PROVIDER_ID
        } else {
            &self.config_provider
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRecord {
    pub id: String,
    pub name: String,
    pub api_url: String,
    pub catalog_file: Option<String>,
    pub model_count: usize,
    #[serde(default = "default_protocol")]
    pub protocol: String,
    #[serde(default = "default_routing_mode")]
    pub routing_mode: String,
    #[serde(default)]
    pub inference_endpoint: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub generation: Option<String>,
}

fn default_protocol() -> String {
    "openai_responses".to_string()
}

fn default_routing_mode() -> String {
    "direct".to_string()
}

pub struct ProviderProfile {
    pub record: ProviderRecord,
    pub auth: Vec<u8>,
    pub config: Vec<u8>,
    pub catalog: Option<Vec<u8>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderRegistry {
    version: u8,
    providers: Vec<ProviderRecord>,
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self {
            version: 1,
            providers: Vec::new(),
        }
    }
}

pub struct ProfileStore {
    root: PathBuf,
}

pub(crate) fn migrate_legacy_profile_storage(codex_home: &Path) -> Result<(), Box<dyn Error>> {
    let legacy = codex_home.join(LEGACY_PROFILE_DIR);
    let current = codex_home.join(PROFILE_DIR);
    if !legacy.exists() || current.exists() {
        return Ok(());
    }
    fs::rename(&legacy, &current).map_err(|error| {
        format!(
            "迁移旧供应商目录失败：{} -> {}：{error}",
            legacy.display(),
            current.display()
        )
    })?;
    Ok(())
}

impl ProfileStore {
    pub fn new(codex_home: &Path) -> Self {
        Self {
            root: codex_home.join(PROFILE_DIR),
        }
    }

    pub fn load_official(&self) -> Result<Option<OfficialProfile>, Box<dyn Error>> {
        load_committed_pair(&self.official_dir())
    }

    pub fn load_official_config(&self) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
        let directory = self.official_dir();
        if let Some(config) = read_optional(&directory.join("config.toml"))? {
            return Ok(Some(config));
        }
        Ok(load_committed_pair(&directory)?.map(|profile| profile.config))
    }

    pub fn save_official(&self, config: &[u8], auth: &[u8]) -> Result<(), Box<dyn Error>> {
        if crate::official_accounts::identity(auth).is_some() {
            let home = self.root.parent().ok_or("官方快照缺少父目录")?;
            let accounts = crate::official_accounts::Store::new(home);
            if read_optional(&home.join("auth.json"))?.as_deref() == Some(auth) {
                accounts.sync_live(auth)?;
            } else {
                accounts.save(auth)?;
            }
        }
        let directory = self.official_dir();
        create_private_dir(&directory)?;
        ensure_legacy_pair_committed(&directory)?;
        atomic_write_private(&directory.join("config.toml"), config)?;
        commit_pair(&directory, config, auth)
    }

    pub fn save_official_config(&self, config: &[u8]) -> Result<(), Box<dyn Error>> {
        let directory = self.official_dir();
        create_private_dir(&directory)?;
        ensure_legacy_pair_committed(&directory)?;
        atomic_write_private(&directory.join("config.toml"), config)?;
        verify_file(&directory.join("config.toml"), config)
    }

    pub fn discard_official_auth(&self) -> Result<(), Box<dyn Error>> {
        let directory = self.official_dir();
        create_private_dir(&directory)?;
        atomic_write_private(&directory.join(CURRENT_FILE), EMPTY_GENERATION.as_bytes())?;
        let generations = directory.join(GENERATIONS_DIR);
        if generations.is_dir() {
            prune_generations(&generations, &generations.join(EMPTY_GENERATION))?;
        }
        remove_optional_file(&directory.join("auth.json"))
    }

    pub fn provider_registry_exists(&self) -> bool {
        self.registry_path().is_file()
    }

    pub fn ensure_provider_registry(&self) -> Result<(), Box<dyn Error>> {
        if !self.provider_registry_exists() {
            self.save_registry(&ProviderRegistry::default())?;
        }
        Ok(())
    }

    pub fn load_settings(&self) -> Result<AppSettings, Box<dyn Error>> {
        let Some(content) = read_optional(&self.settings_path())? else {
            return Ok(AppSettings::default());
        };
        serde_json::from_slice(&content)
            .map_err(|error| format!("应用设置格式无效：{error}").into())
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<(), Box<dyn Error>> {
        create_private_dir(&self.root)?;
        let content = serde_json::to_vec_pretty(settings)?;
        atomic_write_private(&self.settings_path(), &content)?;
        verify_file(&self.settings_path(), &content)
    }

    pub fn keep_official_auth(&self) -> Result<bool, Box<dyn Error>> {
        Ok(self.load_settings()?.keep_official_auth)
    }

    pub fn list_providers(&self) -> Result<Vec<ProviderRecord>, Box<dyn Error>> {
        Ok(self.load_registry()?.providers)
    }

    pub fn load_provider(&self, id: &str) -> Result<ProviderProfile, Box<dyn Error>> {
        validate_provider_id(id)?;
        let registry = self.load_registry()?;
        let record = registry
            .providers
            .into_iter()
            .find(|provider| provider.id == id)
            .ok_or_else(|| format!("供应商不存在：{id}"))?;
        let directory = self.record_dir(&record)?;
        let auth = fs::read(directory.join("auth.json"))
            .map_err(|error| format!("读取供应商 auth.json 失败：{error}"))?;
        let config = fs::read(directory.join("config.toml"))
            .map_err(|error| format!("读取供应商 config.toml 失败：{error}"))?;
        let catalog = match record.catalog_file.as_deref() {
            Some(file) => {
                validate_catalog_file(file)?;
                let path = directory.join(file);
                let content = fs::read(&path)
                    .map_err(|error| format!("读取供应商 models.json 失败：{error}"))?;
                Some(content)
            }
            None => None,
        };
        Ok(ProviderProfile {
            record,
            auth,
            config,
            catalog,
        })
    }

    pub fn save_provider(
        &self,
        id: Option<&str>,
        name: &str,
        api_url: &str,
        auth: &[u8],
        catalog: Option<&[u8]>,
        config: &[u8],
    ) -> Result<ProviderRecord, Box<dyn Error>> {
        let inference_endpoint = format!("{}/responses", crate::config::api_base(api_url));
        self.save_provider_with_routing(
            id,
            name,
            api_url,
            auth,
            catalog,
            "openai_responses",
            "direct",
            Some(&inference_endpoint),
            config,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_provider_with_routing(
        &self,
        id: Option<&str>,
        name: &str,
        api_url: &str,
        auth: &[u8],
        catalog: Option<&[u8]>,
        protocol: &str,
        routing_mode: &str,
        inference_endpoint: Option<&str>,
        config: &[u8],
    ) -> Result<ProviderRecord, Box<dyn Error>> {
        validate_routing(protocol, routing_mode, inference_endpoint)?;
        self.recover_deletions()?;
        let mut registry = self.load_registry()?;
        let existing_index = match id {
            Some(id) => {
                validate_provider_id(id)?;
                Some(
                    registry
                        .providers
                        .iter()
                        .position(|provider| provider.id == id)
                        .ok_or_else(|| format!("供应商不存在：{id}"))?,
                )
            }
            None => None,
        };
        if registry
            .providers
            .iter()
            .enumerate()
            .any(|(index, provider)| {
                Some(index) != existing_index && provider.name.eq_ignore_ascii_case(name)
            })
        {
            return Err(format!("供应商名称已存在：{name}").into());
        }

        let id = existing_index
            .map(|index| registry.providers[index].id.clone())
            .unwrap_or_else(generate_provider_id);
        let old = existing_index
            .map(|_| self.load_provider(&id))
            .transpose()?;
        let root = self.provider_dir(&id);
        let generations = root.join(GENERATIONS_DIR);
        create_private_dir(&generations)?;
        let generation = format!("generation-{}", generate_provider_id());
        let staging = generations.join(format!(".{generation}.tmp"));
        let directory = generations.join(&generation);
        create_private_dir(&staging)?;
        let effective_catalog =
            catalog.or_else(|| old.as_ref().and_then(|profile| profile.catalog.as_deref()));
        let catalog_file = effective_catalog.map(|_| "models-current.json".to_string());
        write_new_private(&staging.join("config.toml"), config)?;
        write_new_private(&staging.join("auth.json"), auth)?;
        if let Some(bytes) = effective_catalog {
            write_new_private(&staging.join("models-current.json"), bytes)?;
        }
        verify_file(&staging.join("auth.json"), auth)?;
        verify_file(&staging.join("config.toml"), config)?;
        sync_directory(&staging)?;
        fs::rename(&staging, &directory)?;
        sync_directory(&generations)?;
        let now = Utc::now().to_rfc3339();
        let record = ProviderRecord {
            id,
            name: name.to_string(),
            api_url: api_url.to_string(),
            catalog_file,
            model_count: effective_catalog
                .map(count_catalog_models)
                .transpose()?
                .unwrap_or(0),
            protocol: protocol.to_string(),
            routing_mode: routing_mode.to_string(),
            inference_endpoint: inference_endpoint.map(str::to_string),
            created_at: old
                .as_ref()
                .map(|profile| profile.record.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
            generation: Some(generation),
        };
        if let Some(index) = existing_index {
            registry.providers[index] = record.clone();
        } else {
            registry.providers.push(record.clone());
        }
        // The registry is the only commit point. A crash before this rename leaves the old pair visible.
        self.save_registry(&registry)?;
        Ok(record)
    }

    pub fn save_provider_without_catalog(
        &self,
        name: &str,
        api_url: &str,
        auth: &[u8],
        config: &[u8],
    ) -> Result<ProviderRecord, Box<dyn Error>> {
        self.save_provider(None, name, api_url, auth, None, config)
    }

    pub fn update_provider_snapshot(
        &self,
        id: &str,
        config: &[u8],
        auth: &[u8],
    ) -> Result<(), Box<dyn Error>> {
        let previous = self.load_provider(id)?;
        self.save_provider_with_routing(
            Some(id),
            &previous.record.name,
            &previous.record.api_url,
            auth,
            previous.catalog.as_deref(),
            &previous.record.protocol,
            &previous.record.routing_mode,
            previous.record.inference_endpoint.as_deref(),
            config,
        )?;
        Ok(())
    }

    // Immutable files keep configuration backups valid across subsequent refreshes.
    pub fn codex_catalog_path(&self, id: &str) -> Result<Option<PathBuf>, Box<dyn Error>> {
        let record = self
            .list_providers()?
            .into_iter()
            .find(|r| r.id == id)
            .ok_or("供应商不存在")?;
        let Some(file) = &record.catalog_file else {
            return Ok(None);
        };
        let home = self.root.parent().ok_or("供应商目录缺少父目录")?;
        let config = read_optional(&home.join("config.toml"))?;
        let preferences = config
            .as_deref()
            .map(|text| catalog_preferences(text, Some(&record)))
            .transpose()?
            .unwrap_or_default();
        let saved = fs::read(self.record_dir(&record)?.join(file))?;
        let cache = read_optional(&home.join("models_cache.json"))?;
        let (path, catalog) =
            self.render_catalog(&record, &saved, cache.as_deref(), &preferences)?;
        publish_catalog(&path, &catalog)?;
        Ok(Some(path))
    }

    fn render_catalog(
        &self,
        record: &ProviderRecord,
        saved: &[u8],
        cache: Option<&[u8]>,
        preferences: &crate::model_catalog::CatalogPreferences,
    ) -> Result<(PathBuf, Vec<u8>), Box<dyn Error>> {
        use sha2::{Digest, Sha256};
        let catalog = crate::model_catalog::codex_catalog_with_context(
            saved,
            cache,
            &record.protocol,
            preferences,
        )?;
        let digest = format!("{:x}", Sha256::digest(&catalog));
        let path = self
            .record_dir(record)?
            .join(format!("models-{digest}.json"));
        Ok((path, catalog))
    }

    pub fn update_provider_catalog(
        &self,
        id: &str,
        catalog: &[u8],
    ) -> Result<ProviderRecord, Box<dyn Error>> {
        validate_provider_id(id)?;
        let model_count = count_catalog_models(catalog)?;
        let mut registry = self.load_registry()?;
        let index = registry
            .providers
            .iter()
            .position(|provider| provider.id == id)
            .ok_or_else(|| format!("供应商不存在：{id}"))?;
        let previous_record = registry.providers[index].clone();
        let directory = self.record_dir(&previous_record)?;
        let catalog_file = previous_record
            .catalog_file
            .clone()
            .unwrap_or_else(|| "models-current.json".to_string());
        validate_catalog_file(&catalog_file)?;
        let path = directory.join(&catalog_file);
        let previous_catalog = read_optional(&path)?;

        atomic_write_private(&path, catalog)?;
        verify_file(&path, catalog)?;

        let mut updated = previous_record;
        updated.catalog_file = Some(catalog_file);
        updated.model_count = model_count;
        updated.updated_at = Utc::now().to_rfc3339();
        registry.providers[index] = updated.clone();
        if let Err(error) = self.save_registry(&registry) {
            let restored = match previous_catalog {
                Some(previous) => atomic_write_private(&path, &previous)
                    .and_then(|()| verify_file(&path, &previous)),
                None => remove_optional_file(&path),
            };
            if let Err(restore) = restored {
                return Err(
                    format!("模型列表更新未提交：{error}；恢复原模型列表失败：{restore}").into(),
                );
            }
            return Err(error);
        }
        Ok(updated)
    }

    pub fn update_provider_routing(
        &self,
        id: &str,
        protocol: &str,
        routing_mode: &str,
        inference_endpoint: Option<&str>,
    ) -> Result<ProviderRecord, Box<dyn Error>> {
        validate_provider_id(id)?;
        validate_routing(protocol, routing_mode, inference_endpoint)?;
        let mut registry = self.load_registry()?;
        let provider = registry
            .providers
            .iter_mut()
            .find(|provider| provider.id == id)
            .ok_or_else(|| format!("供应商不存在：{id}"))?;
        provider.protocol = protocol.to_string();
        provider.routing_mode = routing_mode.to_string();
        provider.inference_endpoint = inference_endpoint.map(str::to_string);
        provider.updated_at = Utc::now().to_rfc3339();
        let updated = provider.clone();
        self.save_registry(&registry)?;
        Ok(updated)
    }

    pub fn delete_provider(&self, id: &str) -> Result<(), Box<dyn Error>> {
        validate_provider_id(id)?;
        self.recover_deletions()?;
        let mut registry = self.load_registry()?;
        let index = registry
            .providers
            .iter()
            .position(|provider| provider.id == id)
            .ok_or_else(|| format!("供应商不存在：{id}"))?;
        let directory = self.provider_dir(id);
        let directory_key = catalog_path_key(&directory)?;
        let refs = self.catalog_references(Some(id))?;
        if refs
            .configs
            .iter()
            .any(|path| path.starts_with(&directory_key))
        {
            return Err("当前配置或其他配置仍在使用该供应商的模型，请先切换或解除引用".into());
        }
        let retained: Vec<_> = refs
            .backups
            .into_iter()
            .filter(|path| path.starts_with(&directory_key))
            .collect();
        if !retained.is_empty() {
            // Backups must remain byte-identical for recovery. Keep their catalogs in place.
            // The marker is inert until the registry commit, after which cleanup can retry.
            for path in &retained {
                validate_catalog_file(
                    path.file_name()
                        .and_then(|v| v.to_str())
                        .unwrap_or_default(),
                )?;
                if !path.is_file()
                    || path
                        .ancestors()
                        .take_while(|p| p.starts_with(&directory_key))
                        .any(Path::is_symlink)
                {
                    return Err("无法安全保留历史备份引用的模型文件，已取消删除".into());
                }
            }
            atomic_write_private(&directory.join(CATALOG_ARCHIVE), b"1")?;
            registry.providers.remove(index);
            self.save_registry(&registry)?;
            return prune_catalog_archive(&directory, &retained).map_err(|error| {
                format!("供应商已从列表移除，文件清理未完成，将在下次刷新时重试：{error}").into()
            });
        }
        let tombstone = self
            .root
            .join(PROVIDERS_DIR)
            .join(format!(".deleting-{id}"));
        if directory.exists() {
            fs::rename(&directory, &tombstone)?;
        }
        registry.providers.remove(index);
        if let Err(error) = self.save_registry(&registry) {
            if tombstone.exists() {
                fs::rename(&tombstone, &directory).map_err(|restore| {
                    format!("删除未提交：{error}；恢复供应商目录失败：{restore}")
                })?;
            }
            return Err(error);
        }
        // Cleanup is retryable on the next list/load; the registry commit has already succeeded.
        Ok(())
    }

    pub fn cleanup(&self) -> Result<(), Box<dyn Error>> {
        self.recover_deletions()?;
        let registry = self.load_registry()?;
        let catalogs = self.catalog_references(None)?.all();
        let root = self.root.join(PROVIDERS_DIR);
        if !root.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_prefix(".deleting-") {
                validate_provider_id(id)?;
                if registry.providers.iter().any(|record| record.id == id) {
                    fs::rename(entry.path(), self.provider_dir(id))?;
                } else {
                    let original = catalog_path_key(&self.provider_dir(id))?;
                    if catalogs.iter().any(|path| path.starts_with(&original)) {
                        return Err(format!(
                            "模型目录仍引用已删除的供应商 {}，保留待清理目录 {}",
                            id,
                            entry.path().display()
                        )
                        .into());
                    }
                    fs::remove_dir_all(entry.path())?;
                }
            } else if entry.file_type()?.is_dir()
                && !registry.providers.iter().any(|record| record.id == name)
                && entry.path().join(CATALOG_ARCHIVE).is_file()
            {
                prune_catalog_archive(&entry.path(), &catalogs)?;
            }
        }
        for record in &registry.providers {
            if record.generation.is_some() {
                let active = self.record_dir(record)?;
                let root = self.provider_dir(&record.id);
                prune_generations_preserving(&root.join(GENERATIONS_DIR), &active, &catalogs)?;
                for entry in fs::read_dir(&root)? {
                    let entry = entry?;
                    if entry.file_type()?.is_file() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if (name == "auth.json"
                            || name == "config.toml"
                            || (name.starts_with("models-") && name.ends_with(".json")))
                            && !catalogs.contains(&catalog_path_key(&entry.path())?)
                        {
                            fs::remove_file(entry.path())?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn recover_deletions(&self) -> Result<(), Box<dyn Error>> {
        for record in self.load_registry()?.providers {
            let pending = self
                .root
                .join(PROVIDERS_DIR)
                .join(format!(".deleting-{}", record.id));
            if pending.exists() {
                let target = self.provider_dir(&record.id);
                fs::rename(&pending, &target).map_err(|error| {
                    format!(
                        "恢复未提交的供应商删除失败 {} -> {}：{error}",
                        pending.display(),
                        target.display()
                    )
                })?;
            }
        }
        Ok(())
    }

    // A catalog path belongs to the user once it is referenced from a saved configuration.
    // Include rollback configurations: deleting their target would make restoration incomplete.
    fn catalog_references(
        &self,
        deleting_provider: Option<&str>,
    ) -> Result<CatalogReferences, Box<dyn Error>> {
        let home = self.root.parent().ok_or("供应商目录缺少父目录")?;
        let mut configs = vec![
            home.join("config.toml"),
            self.official_dir().join("config.toml"),
        ];
        for directory in [self.official_dir(), self.custom_dir()] {
            if let Some(current) = read_optional(&directory.join(CURRENT_FILE))? {
                let generation = std::str::from_utf8(&current)?.trim();
                if generation != EMPTY_GENERATION {
                    validate_generation(generation)?;
                    configs.push(
                        directory
                            .join(GENERATIONS_DIR)
                            .join(generation)
                            .join("config.toml"),
                    );
                }
            } else {
                configs.push(directory.join("config.toml"));
            }
        }
        for record in self.load_registry()?.providers {
            if deleting_provider != Some(record.id.as_str()) {
                configs.push(self.record_dir(&record)?.join("config.toml"));
            }
        }
        let backup_start = configs.len();
        for root in [home.join("cswitch-backups"), home.join("qpp-backups")] {
            if !root.exists() {
                continue;
            }
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    configs.push(entry.path().join("config.toml"));
                    configs.push(entry.path().join("config.applied.toml"));
                }
            }
        }
        let mut result = CatalogReferences::default();
        for (index, source) in configs.into_iter().enumerate() {
            let Some(bytes) = read_optional(&source)? else {
                continue;
            };
            let document = std::str::from_utf8(&bytes)
                .map_err(|error| format!("读取模型目录引用失败 {}：{error}", source.display()))?;
            let document = crate::config::parse_config(document)
                .map_err(|error| format!("解析模型目录引用失败 {}：{error}", source.display()))?;
            let active = document
                .get("model_catalog_json")
                .and_then(toml_edit::Item::as_str);
            // A managed pointer temporarily shadows the user's own catalog. Its
            // generation must survive cleanup until the original path is restored.
            let previous = crate::config::catalog_state(&document)?
                .filter(|(managed, _)| active == Some(managed.as_str()))
                .and_then(|(_, previous)| previous);
            for path in active.into_iter().chain(previous.as_deref()) {
                let path = Path::new(path);
                let paths = if index < backup_start {
                    &mut result.configs
                } else {
                    &mut result.backups
                };
                paths.push(catalog_path_key(&if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    home.join(path)
                })?);
            }
        }
        Ok(result)
    }

    fn record_dir(&self, record: &ProviderRecord) -> Result<PathBuf, Box<dyn Error>> {
        let mut root = self.provider_dir(&record.id);
        let tombstone = self
            .root
            .join(PROVIDERS_DIR)
            .join(format!(".deleting-{}", record.id));
        if !root.exists() && tombstone.exists() {
            root = tombstone;
        }
        match record.generation.as_deref() {
            Some(generation) => {
                validate_generation(generation)?;
                Ok(root.join(GENERATIONS_DIR).join(generation))
            }
            None => Ok(root),
        }
    }

    pub fn load_custom_config(&self) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
        let directory = self.custom_dir();
        if let Some(profile) = load_committed_pair(&directory)? {
            return Ok(Some(profile.config));
        }
        read_optional(&directory.join("config.toml"))
    }

    pub fn load_custom_auth(&self) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
        let directory = self.custom_dir();
        if let Some(profile) = load_committed_pair(&directory)? {
            return Ok(Some(profile.auth));
        }
        read_optional(&directory.join("auth.json"))
    }

    #[cfg(test)]
    pub fn save_custom_config(&self, config: &[u8]) -> Result<(), Box<dyn Error>> {
        let directory = self.custom_dir();
        create_private_dir(&directory)?;
        ensure_legacy_pair_committed(&directory)?;
        atomic_write_private(&directory.join("config.toml"), config)?;
        verify_file(&directory.join("config.toml"), config)
    }

    #[cfg(test)]
    pub fn save_custom_auth(&self, auth: &[u8]) -> Result<(), Box<dyn Error>> {
        let directory = self.custom_dir();
        create_private_dir(&directory)?;
        ensure_legacy_pair_committed(&directory)?;
        atomic_write_private(&directory.join("auth.json"), auth)?;
        verify_file(&directory.join("auth.json"), auth)?;
        if let Some(config) = read_optional(&directory.join("config.toml"))? {
            commit_pair(&directory, &config, auth)?;
        }
        Ok(())
    }

    fn official_dir(&self) -> PathBuf {
        self.root.join("official")
    }

    fn custom_dir(&self) -> PathBuf {
        self.root.join("custom")
    }

    fn registry_path(&self) -> PathBuf {
        self.root.join(PROVIDERS_FILE)
    }

    fn settings_path(&self) -> PathBuf {
        self.root.join(SETTINGS_FILE)
    }

    fn provider_dir(&self, id: &str) -> PathBuf {
        self.root.join(PROVIDERS_DIR).join(id)
    }

    fn load_registry(&self) -> Result<ProviderRegistry, Box<dyn Error>> {
        let Some(content) = read_optional(&self.registry_path())? else {
            return Ok(ProviderRegistry::default());
        };
        let registry: ProviderRegistry = serde_json::from_slice(&content)
            .map_err(|error| format!("供应商列表格式无效：{error}"))?;
        if registry.version != 1 {
            return Err(format!("不支持的供应商列表版本：{}", registry.version).into());
        }
        for provider in &registry.providers {
            validate_provider_id(&provider.id)?;
            if let Some(file) = provider.catalog_file.as_deref() {
                validate_catalog_file(file)?;
            }
        }
        Ok(registry)
    }

    fn save_registry(&self, registry: &ProviderRegistry) -> Result<(), Box<dyn Error>> {
        let content = serde_json::to_vec_pretty(registry)?;
        atomic_write_private(&self.registry_path(), &content)?;
        verify_file(&self.registry_path(), &content)
    }
}

fn catalog_preferences(
    config: &[u8],
    target: Option<&ProviderRecord>,
) -> Result<crate::model_catalog::CatalogPreferences, Box<dyn Error>> {
    let config = crate::config::parse_config(std::str::from_utf8(config)?)
        .map_err(|_| "config.toml 格式无效，无法读取模型设置")?;
    // Never carry a standalone search opt-in across providers or into a relay.
    let standalone = target.is_some_and(|record| {
        record.routing_mode == "direct"
            && crate::config::custom_provider(&config).is_some_and(|custom| {
                let base = record
                    .inference_endpoint
                    .as_deref()
                    .and_then(|url| url.strip_suffix("/responses"))
                    .unwrap_or(&record.api_url);
                custom.get("base_url").and_then(toml_edit::Item::as_str) == Some(base)
                    && custom.get("name").and_then(toml_edit::Item::as_str)
                        == Some(record.name.as_str())
                    && custom
                        .get("supports_standalone_web_search")
                        .and_then(toml_edit::Item::as_bool)
                        == Some(true)
            })
    });
    Ok(crate::model_catalog::CatalogPreferences {
        lite_preserves_search: standalone
            || config.get("web_search").and_then(toml_edit::Item::as_str) == Some("disabled"),
        context_window: config
            .get("model_context_window")
            .and_then(toml_edit::Item::as_integer)
            .filter(|v| *v > 0),
        service_tier: config
            .get("service_tier")
            .and_then(toml_edit::Item::as_str)
            .filter(|v| !v.is_empty() && *v != "default")
            .map(str::to_owned),
    })
}

fn publish_catalog(path: &Path, catalog: &[u8]) -> Result<(), Box<dyn Error>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err("模型目录目标不是常规文件".into()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // The model snapshot already owns this directory. Avoid changing
            // its permissions or replacing a file created while staging.
            atomic_write_checked(path, catalog, || match fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
                Ok(_) => Err("目标模型目录在生成期间已改变，请重试".into()),
            })?
        }
        Err(error) => return Err(error.into()),
    }
    verify_file(path, catalog)
}

fn validate_routing(
    protocol: &str,
    routing_mode: &str,
    inference_endpoint: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    if !matches!(
        protocol,
        "openai_responses" | "openai_chat" | "anthropic_messages"
    ) {
        return Err(format!("不支持的上游协议：{protocol}").into());
    }
    if !matches!(routing_mode, "direct" | "local") {
        return Err(format!("不支持的路由模式：{routing_mode}").into());
    }
    if protocol == "openai_responses" && routing_mode != "direct" {
        return Err("Responses 供应商必须使用直连模式".into());
    }
    if protocol != "openai_responses" && inference_endpoint.is_none() {
        return Err("需要协议转换的供应商缺少推理接口地址".into());
    }
    Ok(())
}

fn validate_provider_id(id: &str) -> Result<(), Box<dyn Error>> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("供应商 ID 无效".into());
    }
    Ok(())
}

fn validate_catalog_file(file: &str) -> Result<(), Box<dyn Error>> {
    let path = Path::new(file);
    if path.components().count() != 1 || !file.starts_with("models-") || !file.ends_with(".json") {
        return Err("供应商模型目录文件名无效".into());
    }
    Ok(())
}

fn generate_provider_id() -> String {
    let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("provider-{created_at:x}-{sequence:x}")
}

fn count_catalog_models(content: &[u8]) -> Result<usize, Box<dyn Error>> {
    let document: serde_json::Value = serde_json::from_slice(content)?;
    document
        .get("models")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .ok_or_else(|| "models.json 缺少 models 数组".into())
}

fn load_committed_pair(directory: &Path) -> Result<Option<OfficialProfile>, Box<dyn Error>> {
    let current = read_optional(&directory.join(CURRENT_FILE))?;
    if let Some(current) = current {
        let generation = std::str::from_utf8(&current)
            .map_err(|error| format!("快照指针不是 UTF-8：{error}"))?
            .trim();
        if generation == EMPTY_GENERATION {
            return Ok(None);
        }
        validate_generation(generation)?;
        let root = directory.join(GENERATIONS_DIR).join(generation);
        let config = fs::read(root.join("config.toml"))
            .map_err(|error| format!("已提交快照缺少 config.toml（{generation}）：{error}"))?;
        let auth = fs::read(root.join("auth.json"))
            .map_err(|error| format!("已提交快照缺少 auth.json（{generation}）：{error}"))?;
        return Ok(Some(OfficialProfile { auth, config }));
    }

    let auth = read_optional(&directory.join("auth.json"))?;
    let config = read_optional(&directory.join("config.toml"))?;
    Ok(match (auth, config) {
        (Some(auth), Some(config)) => Some(OfficialProfile { auth, config }),
        _ => None,
    })
}

fn ensure_legacy_pair_committed(directory: &Path) -> Result<(), Box<dyn Error>> {
    if directory.join(CURRENT_FILE).is_file() {
        return Ok(());
    }
    let config = read_optional(&directory.join("config.toml"))?;
    let auth = read_optional(&directory.join("auth.json"))?;
    if let (Some(config), Some(auth)) = (config, auth) {
        commit_pair(directory, &config, &auth)?;
    }
    Ok(())
}

fn commit_pair(directory: &Path, config: &[u8], auth: &[u8]) -> Result<(), Box<dyn Error>> {
    create_private_dir(directory)?;
    let generations = directory.join(GENERATIONS_DIR);
    create_private_dir(&generations)?;
    let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
    let created_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let generation = format!("generation-{}-{created_at}-{sequence}", std::process::id());
    let staging = generations.join(format!(".{generation}.tmp"));
    let destination = generations.join(&generation);
    let result = (|| -> Result<(), Box<dyn Error>> {
        fs::create_dir(&staging)?;
        #[cfg(unix)]
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700))?;
        write_new_private(&staging.join("config.toml"), config)?;
        write_new_private(&staging.join("auth.json"), auth)?;
        verify_file(&staging.join("config.toml"), config)?;
        verify_file(&staging.join("auth.json"), auth)?;
        sync_directory(&staging)?;
        fs::rename(&staging, &destination)?;
        sync_directory(&generations)?;
        atomic_write_private(&directory.join(CURRENT_FILE), generation.as_bytes())?;
        prune_generations(&generations, &destination)?;
        remove_optional_file(&directory.join("auth.json"))?;
        Ok(())
    })();
    if result.is_err() && staging.is_dir() {
        let _ = fs::remove_dir_all(staging);
    }
    result
}

fn prune_generations(generations: &Path, current: &Path) -> Result<(), Box<dyn Error>> {
    prune_generations_preserving(generations, current, &[])
}

fn prune_generations_preserving(
    generations: &Path,
    current: &Path,
    catalogs: &[PathBuf],
) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(generations)? {
        let entry = entry?;
        let path = entry.path();
        let key = catalog_path_key(&path)?;
        if path == current || catalogs.iter().any(|catalog| catalog.starts_with(&key)) {
            continue;
        }
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    sync_directory(generations)
}

#[derive(Default)]
struct CatalogReferences {
    configs: Vec<PathBuf>,
    backups: Vec<PathBuf>,
}

impl CatalogReferences {
    fn all(mut self) -> Vec<PathBuf> {
        self.configs.append(&mut self.backups);
        self.configs
    }
}

fn prune_catalog_archive(directory: &Path, catalogs: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let key = catalog_path_key(directory)?;
    if !catalogs.iter().any(|path| path.starts_with(&key)) {
        return Ok(fs::remove_dir_all(directory)?);
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            prune_catalog_archive(&path, catalogs)?;
        } else if entry.file_name() != CATALOG_ARCHIVE
            && !catalogs.contains(&catalog_path_key(&path)?)
        {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn catalog_path_key(path: &Path) -> Result<PathBuf, Box<dyn Error>> {
    // Lexical normalization also handles references to files temporarily renamed during deletion.
    let mut normalized = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    #[cfg(windows)]
    {
        normalized = PathBuf::from(normalized.to_string_lossy().to_lowercase());
    }
    Ok(normalized)
}

fn validate_generation(generation: &str) -> Result<(), Box<dyn Error>> {
    if generation.is_empty()
        || !generation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("快照指针中的代次名称无效".into());
    }
    Ok(())
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    match fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读取快照文件失败 {}：{error}", path.display()).into()),
    }
}

fn create_private_dir(path: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(path).map_err(|error| -> Box<dyn Error> {
        format!("创建快照目录失败 {}：{error}", path.display()).into()
    })?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(
        |error| -> Box<dyn Error> {
            format!("设置快照目录权限失败 {}：{error}", path.display()).into()
        },
    )?;
    Ok(())
}

fn remove_optional_file(path: &Path) -> Result<(), Box<dyn Error>> {
    match fs::remove_file(path) {
        Ok(()) => sync_directory(path.parent().ok_or("快照文件没有父目录")?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn write_new_private(path: &Path, content: &[u8]) -> Result<(), Box<dyn Error>> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    file.write_all(content)?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn atomic_write_private(path: &Path, content: &[u8]) -> Result<(), Box<dyn Error>> {
    let parent = path.parent().ok_or("快照文件没有父目录")?;
    create_private_dir(parent)?;
    atomic_write_checked(path, content, || Ok(()))
}

// Revalidate immediately before the rename, after staging and syncing the new contents.
fn atomic_write_checked(
    path: &Path,
    content: &[u8],
    before_rename: impl FnOnce() -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let parent = path.parent().ok_or("快照文件没有父目录")?;
    let temporary = parent.join(format!(
        ".{}.cswitch-{}-{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("profile"),
        std::process::id(),
        NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary)?;
    let result = (|| -> Result<(), Box<dyn Error>> {
        file.write_all(content)?;
        file.sync_all()?;
        before_rename()?;
        replace_file(&temporary, path)?;
        sync_directory(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|error| format!("写入快照文件失败 {}：{error}", path.display()).into())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), Box<dyn Error>> {
    fs::File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(windows)]
fn sync_directory(_path: &Path) -> Result<(), Box<dyn Error>> {
    Ok(())
}

fn verify_file(path: &Path, expected: &[u8]) -> Result<(), Box<dyn Error>> {
    if fs::read(path)? != expected {
        return Err(format!("快照写入验证失败：{}", path.display()).into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    fs::rename(source, destination)?;
    Ok(())
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let source = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn generated_catalog_preserves_cached_reasoning_for_exact_model_ids() {
        let home = tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let original =
            crate::model_catalog::build(["known-model".into(), "known-model-alias".into()])
                .unwrap();
        let provider = store
            .save_provider(
                None,
                "fixture",
                "https://example.invalid/v1",
                br#"{"OPENAI_API_KEY":"fixture"}"#,
                Some(&original.bytes),
                b"",
            )
            .unwrap();
        let public = serde_json::json!({
            "slug": "known-model",
            "default_reasoning_level": "low",
            "supported_reasoning_levels": [{"effort":"low", "description":"Low"}]
        });
        let original = crate::model_catalog::build_with_reasoning(
            ["known-model".into(), "known-model-alias".into()],
            &[public],
        )
        .unwrap();
        store
            .update_provider_catalog(&provider.id, &original.bytes)
            .unwrap();
        let old_path = store.codex_catalog_path(&provider.id).unwrap().unwrap();
        let old_bytes = fs::read(&old_path).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&old_bytes).unwrap();
        assert_eq!(saved["models"][0]["default_reasoning_level"], "low");
        let known = serde_json::json!({
            "slug": "known-model",
            "default_reasoning_level": "high",
            "supported_reasoning_levels": [
                {"effort":"high", "description":"High"},
                {"effort":"xhigh", "description":"Extra high"}
            ],
            "supports_reasoning_summary_parameter": true,
            "default_reasoning_summary": "auto",
            "supports_reasoning_effort_updates": true
        });
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&serde_json::json!({"models": [known.clone()]})).unwrap(),
        )
        .unwrap();
        let path = store.codex_catalog_path(&provider.id).unwrap().unwrap();
        let catalog: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for field in [
            "default_reasoning_level",
            "supported_reasoning_levels",
            "supports_reasoning_summary_parameter",
            "default_reasoning_summary",
            "supports_reasoning_effort_updates",
        ] {
            assert_eq!(catalog["models"][0][field], known[field]);
        }
        assert_eq!(
            catalog["models"][1]["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(catalog["models"][1]["default_reasoning_level"], "medium");
        assert_ne!(path, old_path);
        assert_eq!(fs::read(old_path).unwrap(), old_bytes);
        assert_eq!(
            store.load_provider(&provider.id).unwrap().catalog.unwrap(),
            original.bytes
        );
    }

    #[test]
    fn regenerates_legacy_text_only_catalog_without_changing_backup() {
        let home = tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let legacy = br#"{"models":[{"slug":"vision-model","display_name":"vision-model","input_modalities":["text"]}]}"#;
        let provider = store
            .save_provider(
                None,
                "fixture",
                "https://example.invalid/v1",
                br#"{"OPENAI_API_KEY":"fixture"}"#,
                Some(legacy),
                b"model_provider='custom'\n",
            )
            .unwrap();
        let path = store.codex_catalog_path(&provider.id).unwrap().unwrap();
        let catalog: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(catalog["models"][0]["slug"], "vision-model");
        assert!(catalog["models"][0].get("input_modalities").is_none());
        assert_eq!(
            store.load_provider(&provider.id).unwrap().catalog.unwrap(),
            legacy
        );
    }

    #[test]
    fn stores_official_pair_and_custom_config_separately() {
        let directory = tempdir().expect("tempdir");
        let store = ProfileStore::new(directory.path());
        store
            .save_official(b"model = \"official\"\n", b"{\"tokens\":{}}")
            .expect("save official");
        store
            .save_custom_config(b"model_provider = \"custom\"\n")
            .expect("save custom");

        let official = store
            .load_official()
            .expect("load official")
            .expect("official profile");
        assert_eq!(official.config, b"model = \"official\"\n");
        assert_eq!(official.auth, b"{\"tokens\":{}}");
        assert_eq!(
            store
                .load_custom_config()
                .expect("load custom")
                .expect("custom config"),
            b"model_provider = \"custom\"\n"
        );
        store
            .save_custom_auth(b"{\"OPENAI_API_KEY\":\"fixture-key\"}")
            .expect("save custom auth");
        assert_eq!(
            store
                .load_custom_auth()
                .expect("load custom auth")
                .expect("custom auth"),
            b"{\"OPENAI_API_KEY\":\"fixture-key\"}"
        );
    }

    #[test]
    fn custom_profile_never_exposes_a_half_written_pair() {
        let directory = tempdir().expect("tempdir");
        let store = ProfileStore::new(directory.path());
        store
            .save_custom_config(b"base_url = \"https://first.example\"\n")
            .expect("save first config");
        store
            .save_custom_auth(b"{\"OPENAI_API_KEY\":\"first-key\"}")
            .expect("commit first pair");

        store
            .save_custom_config(b"base_url = \"https://second.example\"\n")
            .expect("stage second config");

        assert_eq!(
            store
                .load_custom_config()
                .expect("load committed config")
                .expect("committed config"),
            b"base_url = \"https://first.example\"\n"
        );
        assert_eq!(
            store
                .load_custom_auth()
                .expect("load committed auth")
                .expect("committed auth"),
            b"{\"OPENAI_API_KEY\":\"first-key\"}"
        );

        store
            .save_custom_auth(b"{\"OPENAI_API_KEY\":\"second-key\"}")
            .expect("commit second pair");
        assert_eq!(
            store
                .load_custom_config()
                .expect("load second config")
                .expect("second config"),
            b"base_url = \"https://second.example\"\n"
        );
        assert_eq!(
            store
                .load_custom_auth()
                .expect("load second auth")
                .expect("second auth"),
            b"{\"OPENAI_API_KEY\":\"second-key\"}"
        );
        let generations = directory
            .path()
            .join(PROFILE_DIR)
            .join("custom")
            .join(GENERATIONS_DIR);
        let entries = fs::read_dir(generations)
            .expect("read generations")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect generations");
        assert_eq!(entries.len(), 1);
        assert!(entries[0].file_type().expect("generation type").is_dir());
        assert!(
            !directory
                .path()
                .join(PROFILE_DIR)
                .join("custom/auth.json")
                .exists()
        );
    }

    #[test]
    fn discarding_official_auth_invalidates_the_committed_pair() {
        let directory = tempdir().expect("tempdir");
        let store = ProfileStore::new(directory.path());
        store
            .save_official(b"model = \"official\"\n", b"{\"tokens\":{}}")
            .expect("save official pair");

        store
            .discard_official_auth()
            .expect("discard official auth");

        assert!(store.load_official().expect("load official").is_none());
        assert_eq!(
            store
                .load_official_config()
                .expect("load retained config")
                .expect("retained config"),
            b"model = \"official\"\n"
        );
        assert_eq!(
            fs::read_dir(
                directory
                    .path()
                    .join(PROFILE_DIR)
                    .join("official")
                    .join(GENERATIONS_DIR)
            )
            .expect("read discarded generations")
            .count(),
            0
        );
    }

    #[test]
    fn migrates_legacy_profiles_once() {
        let directory = tempdir().expect("tempdir");
        let legacy = directory.path().join(LEGACY_PROFILE_DIR);
        fs::create_dir_all(&legacy).expect("create legacy profile directory");
        fs::write(legacy.join("marker"), b"legacy").expect("write legacy marker");

        migrate_legacy_profile_storage(directory.path()).expect("migrate legacy profiles");
        migrate_legacy_profile_storage(directory.path()).expect("repeat migration");

        assert!(!legacy.exists());
        assert_eq!(
            fs::read(directory.path().join(PROFILE_DIR).join("marker"))
                .expect("read migrated marker"),
            b"legacy"
        );
    }

    #[test]
    fn existing_cswitch_profiles_are_never_overwritten_by_legacy_profiles() {
        let directory = tempdir().expect("tempdir");
        let legacy = directory.path().join(LEGACY_PROFILE_DIR);
        let current = directory.path().join(PROFILE_DIR);
        fs::create_dir_all(&legacy).expect("create legacy profile directory");
        fs::create_dir_all(&current).expect("create current profile directory");
        fs::write(legacy.join("marker"), b"legacy").expect("write legacy marker");
        fs::write(current.join("marker"), b"current").expect("write current marker");

        migrate_legacy_profile_storage(directory.path()).expect("skip conflicting migration");

        assert_eq!(
            fs::read(legacy.join("marker")).expect("read legacy"),
            b"legacy"
        );
        assert_eq!(
            fs::read(current.join("marker")).expect("read current"),
            b"current"
        );
    }

    #[test]
    fn keep_official_auth_defaults_off_and_round_trips() {
        let directory = tempdir().expect("tempdir");
        let store = ProfileStore::new(directory.path());
        assert!(!store.keep_official_auth().expect("default setting"));
        store
            .save_settings(&AppSettings {
                keep_official_auth: true,
                ..Default::default()
            })
            .expect("save settings");
        assert!(store.keep_official_auth().expect("saved setting"));
    }
}

#[cfg(test)]
mod generation_regression_tests {
    use super::*;

    #[test]
    fn cleanup_keeps_previous_catalog_while_the_managed_pointer_is_active() {
        let home = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let first = store
            .save_provider(
                None,
                "fixture",
                "https://fixture.invalid",
                b"fixture",
                Some(br#"{"models":[]}"#),
                b"",
            )
            .unwrap();
        let previous = store
            .record_dir(&first)
            .unwrap()
            .join("models-current.json");
        let config = format!(
            "model_catalog_json = {}\n",
            toml_edit::Value::from(previous.to_str().unwrap())
        );
        let managed = home.path().join("current.json");
        let live = crate::config::with_model_catalog(&config, Some(&managed)).unwrap();
        let path = home.path().join("config.toml");
        fs::write(&path, &live).unwrap();
        store
            .update_provider_snapshot(&first.id, b"", b"fixture")
            .unwrap();
        store.cleanup().unwrap();
        assert!(previous.is_file());
        assert!(store.delete_provider(&first.id).is_err());
        fs::write(path, live.replacen("current.json", "external.json", 1)).unwrap();
        store.cleanup().unwrap();
        assert!(!previous.exists());
    }

    #[test]
    fn cleanup_keeps_catalog_referenced_by_live_config_or_backup() {
        for from_backup in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let store = ProfileStore::new(home.path());
            let first = store
                .save_provider(
                    None,
                    "fixture",
                    "https://fixture.test",
                    b"auth",
                    Some(br#"{"models":[]}"#),
                    b"model = 'fixture'\n",
                )
                .unwrap();
            let catalog = store
                .record_dir(&first)
                .unwrap()
                .join("models-current.json");
            let source = if from_backup {
                let backup = home.path().join("cswitch-backups/fixture");
                fs::create_dir_all(&backup).unwrap();
                backup.join("config.toml")
            } else {
                home.path().join("config.toml")
            };
            fs::write(
                &source,
                format!("model_catalog_json = '{}'\n", catalog.display()),
            )
            .unwrap();
            store
                .update_provider_snapshot(&first.id, b"model = 'new'\n", b"new-auth")
                .unwrap();
            store.cleanup().unwrap();
            assert!(
                catalog.is_file(),
                "referenced catalog deleted: {}",
                catalog.display()
            );
            fs::remove_file(source).unwrap();
            store.cleanup().unwrap();
            assert!(
                !catalog.exists(),
                "unreferenced catalog should be collected"
            );
        }
    }

    #[test]
    fn backup_only_delete_retains_catalog_until_last_reference_expires() {
        let home = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let bytes = br#"{"models":[]}"#;
        let record = store
            .save_provider(
                None,
                "fixture",
                "https://fixture.test",
                b"auth",
                Some(bytes),
                b"# fixture",
            )
            .unwrap();
        let root = store.provider_dir(&record.id);
        let generation = store.record_dir(&record).unwrap();
        let catalog = generation.join("models-current.json");
        let config = format!("model_catalog_json = '{}'\n", catalog.display());
        let before = home.path().join("cswitch-backups/one/config.toml");
        let after = home.path().join("qpp-backups/two/config.applied.toml");
        for source in [&before, &after] {
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(source, &config).unwrap();
        }
        fs::remove_file(&catalog).unwrap();
        assert!(store.delete_provider(&record.id).is_err());
        assert_eq!(store.list_providers().unwrap(), vec![record.clone()]);
        fs::write(&catalog, bytes).unwrap();
        store
            .update_provider_snapshot(&record.id, b"# new", b"new")
            .unwrap();
        let current = store
            .record_dir(&store.list_providers().unwrap()[0])
            .unwrap();
        // An interrupted attempt before the registry commit must leave the provider intact.
        fs::write(root.join(CATALOG_ARCHIVE), b"1").unwrap();
        store.cleanup().unwrap();
        assert_eq!(store.load_provider(&record.id).unwrap().auth, b"new");
        store.delete_provider(&record.id).unwrap();
        assert!(store.list_providers().unwrap().is_empty());
        assert!(!current.exists());
        assert!(!generation.join("auth.json").exists());
        assert!(!generation.join("config.toml").exists());
        for source in [before, after] {
            store.cleanup().unwrap();
            assert_eq!(fs::read(&catalog).unwrap(), bytes);
            assert_eq!(fs::read_to_string(&source).unwrap(), config);
            fs::remove_file(source).unwrap();
        }
        store.cleanup().unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn delete_preserves_provider_referenced_by_configuration() {
        let home = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let record = store
            .save_provider(
                None,
                "fixture",
                "https://fixture.test",
                b"auth",
                Some(br#"{"models":[]}"#),
                b"model = 'fixture'\n",
            )
            .unwrap();
        let catalog = store
            .record_dir(&record)
            .unwrap()
            .join("models-current.json");
        fs::write(
            home.path().join("config.toml"),
            format!("model_catalog_json = '{}'\n", catalog.display()),
        )
        .unwrap();
        assert!(store.delete_provider(&record.id).is_err());
        assert!(catalog.is_file());
        assert_eq!(store.load_provider(&record.id).unwrap().auth, b"auth");
    }
    #[test]
    fn partial_generation_is_not_visible_and_cleanup_removes_it() {
        let home = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let first = store
            .save_provider(
                None,
                "fixture",
                "https://fixture.test",
                b"old-auth",
                None,
                b"# old-config",
            )
            .unwrap();
        let dir = store
            .provider_dir(&first.id)
            .join(GENERATIONS_DIR)
            .join("generation-uncommitted");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("auth.json"), b"partial-auth").unwrap();
        assert_eq!(store.load_provider(&first.id).unwrap().auth, b"old-auth");
        store.cleanup().unwrap();
        assert!(!dir.exists());
        let second = store
            .save_provider(
                Some(&first.id),
                "fixture",
                "https://fixture.test",
                b"new-auth",
                None,
                b"# new-config",
            )
            .unwrap();
        assert_eq!(
            store.load_provider(&first.id).unwrap().config,
            b"# new-config"
        );
        store.cleanup().unwrap();
        assert_eq!(
            fs::read_dir(store.provider_dir(&second.id).join(GENERATIONS_DIR))
                .unwrap()
                .count(),
            1
        );
    }
    #[test]
    fn interrupted_delete_is_recovered_before_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let record = store
            .save_provider(
                None,
                "fixture",
                "https://fixture.test",
                b"auth",
                None,
                b"# config",
            )
            .unwrap();
        let tomb = store
            .root
            .join(PROVIDERS_DIR)
            .join(format!(".deleting-{}", record.id));
        fs::rename(store.provider_dir(&record.id), &tomb).unwrap();
        store.cleanup().unwrap();
        assert_eq!(store.load_provider(&record.id).unwrap().auth, b"auth");
        store.delete_provider(&record.id).unwrap();
        store.cleanup().unwrap();
        assert!(!tomb.exists());
        assert!(store.list_providers().unwrap().is_empty());
    }

    #[test]
    fn interrupted_delete_is_recovered_before_an_update_without_listing() {
        let home = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let record = store
            .save_provider(
                None,
                "fixture",
                "https://fixture.test",
                b"old-auth",
                None,
                b"# old-config",
            )
            .unwrap();
        let tomb = store
            .root
            .join(PROVIDERS_DIR)
            .join(format!(".deleting-{}", record.id));
        fs::rename(store.provider_dir(&record.id), &tomb).unwrap();
        store
            .update_provider_snapshot(&record.id, b"# new-config", b"new-auth")
            .unwrap();
        store.cleanup().unwrap();
        assert!(!tomb.exists());
        assert_eq!(store.load_provider(&record.id).unwrap().auth, b"new-auth");
    }

    #[test]
    fn deleting_provider_does_not_pin_its_own_snapshot() {
        let home = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let record = store
            .save_provider(
                None,
                "fixture",
                "https://fixture.test",
                b"auth",
                Some(br#"{"models":[]}"#),
                b"# config",
            )
            .unwrap();
        let catalog = store
            .record_dir(&record)
            .unwrap()
            .join("models-current.json");
        let config = format!("model_catalog_json = '{}'\n", catalog.display());
        store
            .update_provider_snapshot(&record.id, config.as_bytes(), b"auth")
            .unwrap();
        store.delete_provider(&record.id).unwrap();
        store.cleanup().unwrap();
        assert!(store.list_providers().unwrap().is_empty());
        assert!(!catalog.exists());
    }
}
