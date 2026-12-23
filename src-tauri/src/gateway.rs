use crate::profiles::{ProfileStore, ProviderRecord, atomic_write_private};
use crate::{gateway_transform, network, sse};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, OriginalUri, State, WebSocketUpgrade, ws::Message},
    http::HeaderMap,
    response::Response,
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::Notify;

const START_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
// Report an upstream handshake failure before Codex's default 15-second connect deadline.
const WEBSOCKET_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_HEADER: &str = "X-CSwitch-Gateway-Token";
const MAX_BODY: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GatewayState {
    pid: u32,
    port: u16,
    provider_id: String,
    token: String,
    #[serde(default)]
    executable: PathBuf,
    #[serde(default)]
    started: u64,
    #[serde(default)]
    resident: bool,
    #[serde(default)]
    owner_pid: u32,
}

pub(crate) fn local_base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1")
}
fn state_path(home: &Path) -> PathBuf {
    home.join("cswitch-profiles/gateway.json")
}
fn instances(home: &Path) -> PathBuf {
    home.join("cswitch-profiles/gateways")
}
// Startup creates stderr before publishing state. Keep recent orphan logs, including
// failed-start diagnostics, well beyond START_TIMEOUT and any normal shutdown.
const ORPHAN_LOG_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

fn cleanup_historical_logs(home: &Path) {
    cleanup_historical_logs_at(home, SystemTime::now());
}

fn cleanup_historical_logs_at(home: &Path, now: SystemTime) {
    let root = instances(home);
    // Do not follow a redirected instance directory or log symlinks.
    if !fs::symlink_metadata(&root).is_ok_and(|metadata| metadata.file_type().is_dir()) {
        return;
    }
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(id) = name.strip_suffix(".log") else {
            continue;
        };
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file()
            || metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_none_or(|age| age < ORPHAN_LOG_RETENTION)
        {
            continue;
        }
        // Any state entry (even malformed, a symlink, or inaccessible) protects
        // its log. Only a confirmed missing state allows best-effort deletion.
        if matches!(fs::symlink_metadata(path.with_extension("json")), Err(error)
            if error.kind() == std::io::ErrorKind::NotFound)
        {
            let _ = fs::remove_file(&path);
        }
    }
}

fn state_paths(home: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut paths = Vec::new();
    let legacy = state_path(home);
    if legacy.is_file() {
        paths.push(legacy);
    }
    let root = instances(home);
    if root.exists() {
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                paths.push(path);
            }
        }
    }
    Ok(paths)
}
#[cfg(test)]
fn states(home: &Path) -> Result<Vec<(PathBuf, GatewayState)>, Box<dyn Error>> {
    state_paths(home)?
        .into_iter()
        .map(|path| Ok((path.clone(), read_state(&path)?)))
        .collect()
}
fn read_state(path: &Path) -> Result<GatewayState, Box<dyn Error>> {
    let bytes =
        fs::read(path).map_err(|error| format!("读取路由状态失败 {}：{error}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("路由状态格式无效 {}：{error}", path.display()).into())
}
fn write_state(path: &Path, state: &GatewayState) -> Result<(), Box<dyn Error>> {
    atomic_write_private(path, &serde_json::to_vec_pretty(state)?)
}

pub(crate) fn run_from_args<I: IntoIterator<Item = String>>(
    args: I,
) -> Result<bool, Box<dyn Error>> {
    let args = args.into_iter().collect::<Vec<_>>();
    if args.get(1).map(String::as_str) != Some("--cswitch-gateway") {
        return Ok(false);
    }
    let home = Path::new(args.get(2).ok_or("本地路由缺少 Codex 目录参数")?);
    let provider = args.get(3).ok_or("本地路由缺少供应商参数")?;
    let id = args.get(4).ok_or("本地路由缺少实例编号")?;
    if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("本地路由实例编号无效".into());
    }
    let path = instances(home).join(format!("{id}.json"));
    let resident = args.get(5).is_some_and(|arg| arg == "--resident");
    let port = if resident {
        args.get(6).ok_or("缺少固定端口")?.parse()?
    } else {
        0
    };
    let owner_pid = if resident {
        args.get(7).ok_or("缺少主程序编号")?.parse()?
    } else {
        0
    };
    run_server(
        home,
        provider,
        port,
        path,
        resident || args.get(5).is_some_and(|arg| arg == "--official-auth"),
        owner_pid,
    )?;
    Ok(true)
}

// The old gateway remains alive until the config/history transaction commits.
pub(crate) struct PreparedGateway {
    home: PathBuf,
    state: GatewayState,
    process: Option<GatewayChild>,
}
impl PreparedGateway {
    pub fn port(&self) -> u16 {
        self.state.port
    }
    pub fn commit(self) -> Vec<String> {
        let Some(process) = self.process else {
            return Vec::new();
        };
        let active_path = process.path.clone();
        process.detach();
        let mut warnings = Vec::new();
        match stop_matching(&self.home, Some(&active_path), None) {
            Ok(errors) => warnings.extend(
                errors
                    .into_iter()
                    .map(|error| format!("新路由已启用，旧路由清理失败：{error}")),
            ),
            Err(error) => warnings.push(format!("新路由已启用，读取旧路由目录失败：{error}")),
        }
        warnings
    }
}
// std::process::Child has no Drop cleanup. Own it before the first fallible readiness check.
struct GatewayChild {
    path: PathBuf,
    child: Option<Child>,
}
impl GatewayChild {
    fn detach(mut self) {
        if let Some(mut child) = self.child.take() {
            // Reap successfully committed children too, otherwise Unix retains zombie processes.
            thread::spawn(move || {
                // Keep the write end alive until CSwitch exits. Child::wait closes its own stdin.
                let _lifetime = child.stdin.take();
                if let Err(error) = child.wait() {
                    eprintln!("等待本地路由进程退出失败：{error}");
                }
            });
        }
    }
}
impl Drop for GatewayChild {
    fn drop(&mut self) {
        let Some(child) = self.child.as_mut() else {
            return;
        };
        if !matches!(child.try_wait(), Ok(Some(_))) {
            if let Err(error) = child.kill() {
                eprintln!(
                    "结束未提交路由失败，进程 {}，状态 {}：{error}",
                    child.id(),
                    self.path.display()
                );
                return;
            }
            if let Err(error) = child.wait() {
                eprintln!("回收未提交路由失败，进程 {}：{error}", child.id());
                return;
            }
        }
        if let Err(error) = fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("清理未提交路由状态失败 {}：{error}", self.path.display());
        }
    }
}
pub(crate) fn prepare(home: &Path, provider: &str) -> Result<PreparedGateway, Box<dyn Error>> {
    prepare_with_executable(home, provider, &std::env::current_exe()?)
}

fn prepare_with_executable(
    home: &Path,
    provider: &str,
    executable: &Path,
) -> Result<PreparedGateway, Box<dyn Error>> {
    prepare_gateway(home, provider, executable, false, None)
}

// The pipe gives the relay exactly the lifetime of its owning CSwitch process.
// The saved listening port is reused after restart and across all route changes.
pub(crate) fn prepare_resident(
    home: &Path,
    provider: &str,
    port: u16,
) -> Result<PreparedGateway, Box<dyn Error>> {
    for path in state_paths(home)? {
        let state = read_state(&path)?;
        if state.resident && state.port == port && health_check(&state) {
            if state.owner_pid != std::process::id() {
                return Err("本地路由由另一个 CSwitch 实例运行，请先退出旧实例".into());
            }
            return Ok(PreparedGateway {
                home: home.into(),
                state,
                process: None,
            });
        }
    }
    #[cfg(test)]
    let executable = PathBuf::from(
        std::env::var_os("CSWITCH_TEST_BINARY").ok_or("该进程测试需要 CSWITCH_TEST_BINARY")?,
    );
    #[cfg(not(test))]
    let executable = std::env::current_exe()?;
    prepare_gateway(home, provider, &executable, true, Some(port))
}

pub(crate) fn restore_resident(home: &Path) -> Result<(), Box<dyn Error>> {
    cleanup_historical_logs(home);
    let store = ProfileStore::new(home);
    let Some(route) = store.load_settings()?.official_route else {
        return Ok(());
    };
    if !route.resident {
        return Ok(());
    }
    let text = fs::read_to_string(home.join("config.toml"))?;
    crate::app::verify_route_config(&text, &route)?;
    let warnings =
        prepare_resident(home, &route.provider_id, route_port(&route.local_base_url)?)?.commit();
    if !warnings.is_empty() {
        return Err(warnings.join("；").into());
    }
    Ok(())
}

pub(crate) fn route_port(base_url: &str) -> Result<u16, Box<dyn Error>> {
    let url = url::Url::parse(base_url)?;
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") || url.path() != "/v1" {
        return Err("已保存的本地路由地址无效".into());
    }
    url.port().ok_or_else(|| "已保存的本地路由缺少端口".into())
}

#[cfg(test)]
fn prepare_official(home: &Path, provider: &str) -> Result<PreparedGateway, Box<dyn Error>> {
    let executable = PathBuf::from(std::env::var_os("CSWITCH_TEST_BINARY").expect("test binary"));
    prepare_gateway(home, provider, &executable, true, None)
}

fn prepare_gateway(
    home: &Path,
    provider: &str,
    executable: &Path,
    official: bool,
    resident_port: Option<u16>,
) -> Result<PreparedGateway, Box<dyn Error>> {
    cleanup_historical_logs(home);
    let id = format!("{:032x}", rand::random::<u128>());
    let root = instances(home);
    fs::create_dir_all(&root)?;
    let path = root.join(format!("{id}.json"));
    let log = root.join(format!("{id}.log"));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut command = Command::new(executable);
    command
        .args(["--cswitch-gateway"])
        .arg(home)
        .arg(provider)
        .arg(&id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(options.open(&log)?));
    if let Some(port) = resident_port {
        command
            .arg("--resident")
            .arg(port.to_string())
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped());
    } else if official {
        command.arg("--official-auth");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    await_started(home, provider, path, &log, command.spawn()?)
}

fn await_started(
    home: &Path,
    provider: &str,
    path: PathBuf,
    log: &Path,
    child: Child,
) -> Result<PreparedGateway, Box<dyn Error>> {
    let mut process = GatewayChild {
        path,
        child: Some(child),
    };
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let child = process.child.as_mut().expect("startup owns its child");
        if process.path.exists() {
            let state = read_state(&process.path).map_err(|error| {
                format!(
                    "读取启动路由状态失败 {}：{error}；日志：{}",
                    process.path.display(),
                    log.display()
                )
            })?;
            if state.pid == child.id() && state.provider_id == provider && health_check(&state) {
                return Ok(PreparedGateway {
                    home: home.into(),
                    state,
                    process: Some(process),
                });
            }
        }
        if let Some(status) = child.try_wait()? {
            let detail = fs::read_to_string(log)?;
            return Err(format!(
                "本地路由启动失败（{status}）：{}；日志：{}",
                detail.trim(),
                log.display()
            )
            .into());
        }
        if Instant::now() >= deadline {
            return Err(format!("本地路由启动超时；日志：{}", log.display()).into());
        }
        thread::sleep(Duration::from_millis(60));
    }
}
pub(crate) fn active_base_url(home: &Path, provider: &str) -> Option<String> {
    let text = fs::read_to_string(home.join("config.toml")).ok()?;
    let document = crate::config::parse_config(&text).ok()?;
    let url = crate::config::custom_provider(&document)?
        .get("base_url")?
        .as_str()?;
    state_paths(home)
        .ok()?
        .into_iter()
        .filter_map(|path| read_state(&path).ok())
        .find(|state| state.provider_id == provider && local_base_url(state.port) == url)
        .map(|state| local_base_url(state.port))
}
pub(crate) fn stop_provider(home: &Path, provider: &str) -> Result<(), Box<dyn Error>> {
    finish_stopping(stop_matching(home, None, Some(provider))?)
}
pub(crate) fn stop(home: &Path) -> Result<(), Box<dyn Error>> {
    finish_stopping(stop_matching(home, None, None)?)
}
fn finish_stopping(errors: Vec<String>) -> Result<(), Box<dyn Error>> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；").into())
    }
}
fn stop_matching(
    home: &Path,
    keep: Option<&Path>,
    provider: Option<&str>,
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut errors = Vec::new();
    for path in state_paths(home)? {
        if keep == Some(path.as_path()) {
            continue;
        }
        let result = (|| {
            let state = read_state(&path)?;
            // A resident listener belongs to the application, not its initial provider.
            if provider.is_some() && state.resident {
                return Ok::<_, Box<dyn Error>>(());
            }
            if provider.is_none_or(|provider| provider == state.provider_id) {
                stop_state(&path, &state)?;
            }
            Ok::<_, Box<dyn Error>>(())
        })();
        if let Err(error) = result {
            errors.push(error.to_string());
        }
    }
    cleanup_historical_logs(home);
    Ok(errors)
}
fn control_client() -> Result<reqwest::blocking::Client, Box<dyn Error>> {
    Ok(reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(CONTROL_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}
fn health_check(state: &GatewayState) -> bool {
    control_client()
        .and_then(|client| {
            Ok(client
                .get(format!("http://127.0.0.1:{}/health", state.port))
                .header(TOKEN_HEADER, &state.token)
                .send()?)
        })
        .is_ok_and(|response| response.status().is_success())
}
fn stop_state(path: &Path, state: &GatewayState) -> Result<(), Box<dyn Error>> {
    let response = control_client()?
        .post(format!("http://127.0.0.1:{}/shutdown", state.port))
        .header(TOKEN_HEADER, &state.token)
        .send();
    if response.is_ok_and(|r| r.status().is_success()) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while path.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(30));
        }
        if !path.exists() {
            return Ok(());
        }
    }
    let mut system = sysinfo::System::new();
    system.refresh_processes(
        sysinfo::ProcessesToUpdate::Some(&[sysinfo::Pid::from_u32(state.pid)]),
        true,
    );
    if let Some(process) = system.process(sysinfo::Pid::from_u32(state.pid)) {
        // Never terminate a reused PID or an unverified legacy process.
        if state.started == 0
            || process.start_time() != state.started
            || process.exe() != Some(state.executable.as_path())
        {
            return Err(format!(
                "路由进程身份不匹配，保留进程 {}，请检查 {}",
                state.pid,
                path.display()
            )
            .into());
        }
        if !process.kill() {
            return Err(format!("系统拒绝结束路由进程 {}", state.pid).into());
        }
    }
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

struct ProviderRoute {
    record: ProviderRecord,
    auth: Vec<u8>,
    output_limits: Option<gateway_transform::OutputLimits>,
}

struct Routes {
    store: ProfileStore,
    anthropic: Mutex<Option<Arc<ProviderRoute>>>,
}

impl Routes {
    fn new(home: &Path) -> Self {
        Self {
            store: ProfileStore::new(home),
            anthropic: Mutex::new(None),
        }
    }

    fn provider(&self, id: &str) -> Result<Arc<ProviderRoute>, Box<dyn Error>> {
        // Catalog refreshes update the record in place without changing its generation.
        // Keep the index and credentials together for requests already in flight.
        // Never hold the cache lock during disk access or catalog parsing.
        let cached = self
            .anthropic
            .lock()
            .map_err(|_| "路由快照锁已损坏")?
            .clone();
        if let Some(route) = cached
            && route.record.id == id
            && self.store.list_providers()?.contains(&route.record)
        {
            return Ok(route);
        }
        let profile = self.store.load_provider(id)?;
        let anthropic = profile.record.protocol == "anthropic_messages";
        let output_limits = profile
            .catalog
            .as_deref()
            .filter(|_| anthropic)
            .map(|catalog| crate::model_catalog::output_limits(catalog).map_err(|e| e.to_string()));
        let route = Arc::new(ProviderRoute {
            record: profile.record,
            auth: profile.auth,
            output_limits,
        });
        if anthropic {
            *self.anthropic.lock().map_err(|_| "路由快照锁已损坏")? = Some(Arc::clone(&route));
        }
        Ok(route)
    }
}

#[derive(Clone)]
struct Runtime {
    target: Destination,
    routes: Arc<Routes>,
    native_openai: bool,
    state: GatewayState,
    client: reqwest::Client,
    shutdown: Arc<Notify>,
    official_home: Option<PathBuf>,
    resident: bool,
}
#[derive(Clone)]
enum Destination {
    Provider(Arc<ProviderRoute>),
    Official(String),
}
impl Destination {
    fn protocol(&self) -> &str {
        match self {
            Self::Provider(p) => &p.record.protocol,
            Self::Official(_) => "openai_responses",
        }
    }
    fn provider(&self) -> Result<&ProviderRoute, String> {
        match self {
            Self::Provider(p) => Ok(p),
            Self::Official(_) => Err("官方路由没有第三方密钥".into()),
        }
    }
    fn identity(&self) -> String {
        match self {
            Self::Official(url) => format!("official:{url}"),
            Self::Provider(p) => format!(
                "{}:{}",
                p.record.id,
                p.record
                    .generation
                    .as_deref()
                    .unwrap_or(&p.record.updated_at)
            ),
        }
    }
    fn is_official(&self) -> bool {
        matches!(self, Self::Official(_))
    }
}

fn selected_destination(routes: &Routes) -> Result<(Destination, bool), Box<dyn Error>> {
    let route = routes
        .store
        .load_settings()?
        .official_route
        .ok_or("本地路由尚未提交或已经停用")?;
    if route.provider_id == "openai" {
        let base = if route.config_provider == "openai" {
            route.previous_base_url
        } else {
            None
        };
        Ok((
            Destination::Official(
                base.unwrap_or_else(|| "https://chatgpt.com/backend-api/codex".into()),
            ),
            route.native_openai,
        ))
    } else {
        Ok((
            Destination::Provider(routes.provider(&route.provider_id)?),
            route.native_openai,
        ))
    }
}

impl Runtime {
    async fn selected(&self) -> Result<Self, String> {
        let mut data = self.clone();
        if !data.resident && data.target.protocol() != "anthropic_messages" {
            return Ok(data);
        }
        tokio::task::spawn_blocking(move || {
            if data.resident {
                (data.target, data.native_openai) =
                    selected_destination(&data.routes).map_err(|e| e.to_string())?;
            } else {
                // A fixed gateway can pick up a refreshed catalog, not a staged key or endpoint.
                let pinned = data.target.provider()?;
                let current = data
                    .routes
                    .provider(&pinned.record.id)
                    .map_err(|e| e.to_string())?;
                if current.record.protocol == pinned.record.protocol
                    && current.record.inference_endpoint == pinned.record.inference_endpoint
                    && current.auth == pinned.auth
                {
                    data.target = Destination::Provider(current);
                }
            }
            Ok(data)
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

fn run_server(
    home: &Path,
    provider: &str,
    port: u16,
    path: PathBuf,
    official: bool,
    owner_pid: u32,
) -> Result<(), Box<dyn Error>> {
    let provider_id = provider.to_string();
    let routes = Arc::new(Routes::new(home));
    let target = if provider == "openai" && owner_pid != 0 {
        Destination::Official("https://chatgpt.com/backend-api/codex".into())
    } else {
        Destination::Provider(routes.provider(provider)?)
    };
    if !official && target.provider()?.record.routing_mode != "local" {
        return Err("供应商没有启用本地路由".into());
    }
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        // Port zero is assigned directly to the listening socket; no probe/rebind race.
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        let mut system = sysinfo::System::new();
        let pid = sysinfo::get_current_pid()?;
        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
        let started = system
            .process(pid)
            .ok_or("读取本地路由进程身份失败")?
            .start_time();
        let state = GatewayState {
            pid: std::process::id(),
            port: listener.local_addr()?.port(),
            provider_id,
            resident: owner_pid != 0,
            owner_pid,
            token: format!("{:032x}", rand::random::<u128>()),
            executable: std::env::current_exe()?,
            started,
        };
        let shutdown = Arc::new(Notify::new());
        let data = Runtime {
            target,
            routes,
            native_openai: false,
            resident: owner_pid != 0,
            state: state.clone(),
            client: network::async_builder()?.build()?,
            shutdown: shutdown.clone(),
            official_home: official.then(|| home.to_path_buf()),
        };
        if owner_pid != 0 {
            let stopped = shutdown.clone();
            thread::spawn(move || {
                // EOF also arrives after a crash or forced termination of the owner.
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                stopped.notify_one();
            });
        }
        let app = Router::new()
            .route("/health", get(health))
            .route("/shutdown", post(shutdown_handler))
            .route("/models", get(models))
            .route("/v1/models", get(models))
            .route("/responses", post(inference).get(websocket))
            .route("/v1/responses", post(inference).get(websocket))
            .route("/responses/compact", post(inference))
            .route("/v1/responses/compact", post(inference))
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .with_state(data);
        write_state(&path, &state)?;
        // Dropping the server also drops pending requests and their upstream streams.
        tokio::select! { result=axum::serve(listener,app)=>result?, _=shutdown.notified()=>{} }
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok::<(), Box<dyn Error>>(())
    })
}
async fn health(State(data): State<Runtime>, headers: HeaderMap) -> Response {
    if headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()) != Some(&data.state.token) {
        return error(403, "本地路由控制凭据无效");
    }
    response(
        200,
        "application/json",
        Body::from(json!({"providerId":data.state.provider_id}).to_string()),
    )
}
async fn shutdown_handler(State(data): State<Runtime>, headers: HeaderMap) -> Response {
    if headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()) != Some(&data.state.token) {
        return error(403, "本地路由控制凭据无效");
    }
    let signal = data.shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        signal.notify_one();
    });
    response(200, "application/json", Body::from("{}"))
}
fn response(status: u16, kind: &str, body: Body) -> Response {
    Response::builder()
        .status(status)
        .header("Content-Type", kind)
        .body(body)
        .expect("static response headers")
}
fn error(status: u16, message: &str) -> Response {
    response(
        status,
        "application/json",
        Body::from(json!({"error":{"message":message,"type":"cswitch_gateway_error"}}).to_string()),
    )
}

fn upstream_status(status: u16) -> u16 {
    // A provider key rejection is not a rejection of Codex's official login.
    if status == 401 { 502 } else { status }
}
async fn inference(
    State(data): State<Runtime>,
    OriginalUri(uri): OriginalUri,
    mut headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let data = match data.selected().await {
        Ok(data) => data,
        Err(e) => return error(503, &e),
    };
    // Codex compresses HTTP requests in ChatGPT auth mode. Official upstreams
    // understand that encoding; third-party Responses and conversion APIs may not.
    let bytes = if !data.target.is_official() && headers.contains_key("content-encoding") {
        match authorized(&data, &headers).await {
            Ok(true) => {}
            Ok(false) => return error(401, "本地路由鉴权失败"),
            Err(reason) => return error(503, &reason),
        }
        let encoding = headers.remove("content-encoding").expect("header exists");
        let decoded =
            tokio::task::spawn_blocking(move || decode_request_body(&encoding, bytes)).await;
        match decoded {
            Ok(Ok(bytes)) => {
                headers.remove("content-length");
                bytes
            }
            Ok(Err(reason)) => return error(400, &reason),
            Err(_) => return error(500, "解压请求的任务异常结束"),
        }
    } else {
        bytes
    };
    if data.target.protocol() == "openai_responses" {
        let bytes = if data.target.is_official() {
            match sanitize_official_request(&mut headers, bytes) {
                Ok(bytes) => bytes,
                Err(reason) => return error(400, &reason),
            }
        } else {
            bytes
        };
        return match passthrough(data, uri.path(), headers, bytes).await {
            Ok(response) => response,
            Err(reason) => error(502, &reason),
        };
    }
    if uri.path().ends_with("/compact") {
        return error(501, "转换供应商未提供 Responses compact 接口");
    }
    match forward(data, headers, bytes).await {
        Ok(response) => response,
        Err(message) => error(502, &message),
    }
}

fn sanitize_official_request(headers: &mut HeaderMap, bytes: Bytes) -> Result<Bytes, String> {
    let original = bytes.clone();
    let decoded = if let Some(encoding) = headers.get("content-encoding") {
        if encoding == "zstd" {
            match decode_request_body(encoding, bytes) {
                Ok(decoded) => decoded,
                Err(_) => return Ok(original),
            }
        } else {
            return Ok(original);
        }
    } else {
        bytes
    };
    let Ok(mut body) = serde_json::from_slice::<Value>(&decoded) else {
        return Ok(original);
    };
    if !gateway_transform::sanitize_official_responses_body(&mut body) {
        return Ok(original);
    }
    headers.remove("content-encoding");
    headers.remove("content-length");
    serde_json::to_vec(&body)
        .map(Bytes::from)
        .map_err(|_| "修复官方历史消息 ID 失败".to_string())
}

fn sanitize_official_websocket_text(text: &str) -> String {
    if let Ok(mut event) = serde_json::from_str::<Value>(text)
        && event["type"] == "response.create"
        && gateway_transform::sanitize_official_responses_body(&mut event)
    {
        return event.to_string();
    }
    text.to_owned()
}

fn decode_request_body(encoding: &axum::http::HeaderValue, bytes: Bytes) -> Result<Bytes, String> {
    use std::io::Read;
    if encoding == "identity" {
        return Ok(bytes);
    }
    if encoding != "zstd" {
        return Err("本地路由暂不支持该 Content-Encoding，请使用 zstd 或未压缩 JSON".into());
    }
    let decoder =
        zstd::stream::read::Decoder::new(bytes.as_ref()).map_err(|_| "zstd 请求体格式无效")?;
    let mut result = Vec::new();
    decoder
        .take((MAX_BODY + 1) as u64)
        .read_to_end(&mut result)
        .map_err(|_| "zstd 请求体解压失败")?;
    if result.len() > MAX_BODY {
        return Err("解压后的请求体超过 32 MiB".into());
    }
    Ok(Bytes::from(result))
}

#[cfg(test)]
mod official_request_tests {
    use super::*;

    #[test]
    fn websocket_history_repair_preserves_incremental_state_and_tool_pairs() {
        let request = json!({"type":"response.create","previous_response_id":"resp_keep","input":[
            {"type":"message","id":"call_wrong","role":"assistant","content":[{"type":"output_text","text":"keep"}]},
            {"type":"function_call","id":"fc_keep","call_id":"call_pair","name":"tool","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_pair","output":"ok"}
        ]});
        let repaired: Value =
            serde_json::from_str(&sanitize_official_websocket_text(&request.to_string())).unwrap();
        let mut expected = request;
        expected["input"][0].as_object_mut().unwrap().remove("id");
        assert_eq!(repaired, expected);
        assert_eq!(sanitize_official_websocket_text("not-json"), "not-json");
    }

    #[test]
    fn removes_invalid_local_message_ids_and_preserves_other_ids() {
        let mut headers = HeaderMap::new();
        let body = serde_json::to_vec(&json!({
            "model": "fixture",
            "input": [
                {"type": "message", "role": "assistant", "id": "item_local", "content": [{"type": "output_text", "text": "old"}]},
                {"type": "function_call", "id": "fc_keep", "call_id": "call_1", "name": "tool", "arguments": "{}"}
            ]
        })).unwrap();
        let result = sanitize_official_request(&mut headers, Bytes::from(body)).unwrap();
        let result: Value = serde_json::from_slice(&result).unwrap();
        assert!(result["input"][0].get("id").is_none());
        assert_eq!(result["input"][1]["id"], "fc_keep");
        assert!(headers.get("content-encoding").is_none());
    }

    #[test]
    fn repairs_zstd_requests_and_removes_stale_encoding_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-encoding",
            axum::http::HeaderValue::from_static("zstd"),
        );
        let plain = serde_json::to_vec(&json!({
            "input": [{"type": "message", "role": "assistant", "id": "item_local", "content": [{"type": "output_text", "text": "old"}]}]
        })).unwrap();
        let compressed = zstd::stream::encode_all(plain.as_slice(), 0).unwrap();
        let result = sanitize_official_request(&mut headers, Bytes::from(compressed)).unwrap();
        let result: Value = serde_json::from_slice(&result).unwrap();
        assert!(result["input"][0].get("id").is_none());
        assert!(headers.get("content-encoding").is_none());
        assert!(headers.get("content-length").is_none());
    }

    #[test]
    fn leaves_non_json_and_unknown_encodings_unchanged() {
        let original = Bytes::from_static(b"not-json");
        let mut headers = HeaderMap::new();
        assert_eq!(
            sanitize_official_request(&mut headers, original.clone()).unwrap(),
            original
        );
        headers.insert(
            "content-encoding",
            axum::http::HeaderValue::from_static("gzip"),
        );
        assert_eq!(
            sanitize_official_request(&mut headers, original.clone()).unwrap(),
            original
        );
        assert_eq!(headers.get("content-encoding").unwrap(), "gzip");
    }
}

#[cfg(test)]
mod request_encoding_tests {
    use super::*;

    #[test]
    fn decodes_codex_zstd_and_rejects_corrupt_or_oversized_bodies() {
        let body = br#"{"model":"unchanged","input":"fixture","stream":true}"#;
        let encoding = axum::http::HeaderValue::from_static("zstd");
        let compressed = zstd::stream::encode_all(body.as_slice(), 0).unwrap();
        assert_eq!(
            decode_request_body(&encoding, compressed.into())
                .unwrap()
                .as_ref(),
            body
        );
        assert!(decode_request_body(&encoding, Bytes::from_static(b"corrupt")).is_err());
        let large = zstd::stream::encode_all(vec![b'a'; MAX_BODY + 1].as_slice(), 0).unwrap();
        assert!(
            decode_request_body(&encoding, large.into())
                .unwrap_err()
                .contains("32 MiB")
        );
        assert!(
            decode_request_body(
                &axum::http::HeaderValue::from_static("unknown"),
                Bytes::new()
            )
            .is_err()
        );
    }
}
// Only the local relay sees the ChatGPT bearer; upstream receives the selected provider key.
async fn authorized(data: &Runtime, headers: &HeaderMap) -> Result<bool, String> {
    let token = if let Some(home) = data.official_home.as_ref() {
        let bytes = tokio::fs::read(home.join("auth.json"))
            .await
            .map_err(|_| "读取官方凭据失败")?;
        let auth: Value = serde_json::from_slice(&bytes).map_err(|_| "官方凭据格式无效")?;
        auth.get("tokens")
            .and_then(|v| v.get("access_token"))
            .or_else(|| auth.get("access_token"))
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        crate::config::api_key_from_auth(&data.target.provider()?.auth)
            .map_err(|e| e.to_string())?
    };
    Ok(token.is_some_and(|token| {
        !token.is_empty()
            && headers.get("Authorization").and_then(|h| h.to_str().ok())
                == Some(format!("Bearer {token}").as_str())
    }))
}

fn upstream_request(
    data: &Runtime,
    method: reqwest::Method,
    endpoint: &str,
    headers: &HeaderMap,
) -> Result<reqwest::RequestBuilder, String> {
    let mut request = data.client.request(method, endpoint);
    if data.target.is_official() {
        for (name, value) in headers {
            if !matches!(
                name.as_str(),
                "host"
                    | "connection"
                    | "upgrade"
                    | "content-length"
                    | "transfer-encoding"
                    | "authorization"
                    | "proxy-authorization"
            ) && !name.as_str().starts_with("sec-websocket-")
                && !name.as_str().starts_with("x-cswitch-")
            {
                request = request.header(name, value);
            }
        }
        request = request.header(
            "authorization",
            headers.get("authorization").ok_or("缺少官方授权")?,
        );
        return Ok(request);
    }
    let key = crate::config::api_key_from_auth(&data.target.provider()?.auth)
        .map_err(|e| e.to_string())?
        .ok_or("供应商缺少 API Key")?;
    request = request.bearer_auth(key);
    for name in [
        "content-type",
        "content-encoding",
        "accept",
        "openai-beta",
        "x-client-request-id",
        "x-codex-turn-state",
        "x-codex-turn-metadata",
    ] {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    Ok(request)
}

fn response_endpoint(data: &Runtime, path: &str) -> Result<String, String> {
    let endpoint = match &data.target {
        Destination::Official(base) => format!("{}/responses", base.trim_end_matches('/')),
        Destination::Provider(p) => p
            .record
            .inference_endpoint
            .clone()
            .ok_or("供应商缺少推理接口")?,
    };
    Ok(if path.ends_with("/compact") {
        format!("{}/compact", endpoint.trim_end_matches('/'))
    } else {
        endpoint
    })
}

async fn relay_response(upstream: reqwest::Response, official: bool) -> Result<Response, String> {
    if !official && upstream.status().as_u16() == 401 {
        return Ok(error(
            502,
            "供应商返回 401：请检查该供应商的 API Key，官方登录凭据保持不变",
        ));
    }
    let mut builder = Response::builder().status(upstream.status());
    for (name, value) in upstream.headers() {
        if !matches!(
            name.as_str(),
            "connection" | "transfer-encoding" | "content-length" | "set-cookie"
        ) {
            builder = builder.header(name, value);
        }
    }
    builder
        .body(Body::from_stream(upstream.bytes_stream()))
        .map_err(|e| e.to_string())
}

async fn models(
    State(data): State<Runtime>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let data = data.selected().await?;
        if !authorized(&data, &headers).await? {
            return Ok(error(401, "本地路由请求凭据无效"));
        }
        // Codex's official models endpoint includes capabilities missing from generic /v1/models.
        // Pass the response through verbatim; never invent context or reasoning parameters.
        let base = match &data.target {
            Destination::Official(base) => base.clone(),
            Destination::Provider(p) => crate::upstream::base_url_for_endpoint(
                p.record
                    .inference_endpoint
                    .as_deref()
                    .ok_or("供应商缺少推理接口")?,
                &p.record.protocol,
            )
            .map_err(|e| e.to_string())?,
        };
        let mut endpoint = format!("{}/models", base.trim_end_matches('/'));
        if let Some(query) = uri.query() {
            endpoint.push('?');
            endpoint.push_str(query);
        }
        let upstream = upstream_request(&data, reqwest::Method::GET, &endpoint, &headers)?
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        relay_response(upstream, data.target.is_official()).await
    }
    .await;
    match result {
        Ok(response) => response,
        Err(reason) => error(502, &reason),
    }
}

async fn passthrough(
    data: Runtime,
    path: &str,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, String> {
    if !authorized(&data, &headers).await? {
        return Ok(error(401, "本地路由请求凭据无效"));
    }
    let endpoint = response_endpoint(&data, path)?;
    let upstream = upstream_request(&data, reqwest::Method::POST, &endpoint, &headers)?
        .body(bytes)
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    relay_response(upstream, data.target.is_official()).await
}

type UpstreamSocket = tokio_tungstenite::WebSocketStream<reqwest::Upgraded>;

async fn connect_websocket(
    data: &Runtime,
    headers: &HeaderMap,
) -> Result<UpstreamSocket, (u16, String)> {
    use tokio_tungstenite::tungstenite::{
        handshake::client::generate_key, handshake::derive_accept_key, protocol::Role,
    };
    tokio::time::timeout(WEBSOCKET_HANDSHAKE_TIMEOUT, async {
        let endpoint = response_endpoint(data, "/responses").map_err(|e| (502, e))?;
        let key = generate_key();
        let upstream = upstream_request(data, reqwest::Method::GET, &endpoint, headers)
            .map_err(|e| (502, e))?
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", &key)
            .send()
            .await
            .map_err(|e| (502, e.without_url().to_string()))?;
        if upstream.status().as_u16() != 101 {
            let status = if data.target.is_official() {
                upstream.status().as_u16()
            } else {
                upstream_status(upstream.status().as_u16())
            };
            return Err((
                status,
                format!("上游 WebSocket 握手返回 {}", upstream.status()),
            ));
        }
        if upstream
            .headers()
            .get("Sec-WebSocket-Accept")
            .and_then(|v| v.to_str().ok())
            != Some(derive_accept_key(key.as_bytes()).as_str())
        {
            return Err((502, "上游 WebSocket 握手校验失败".into()));
        }
        let upgraded = upstream
            .upgrade()
            .await
            .map_err(|e| (502, e.without_url().to_string()))?;
        Ok(tokio_tungstenite::WebSocketStream::from_raw_socket(upgraded, Role::Client, None).await)
    })
    .await
    .map_err(|_| {
        (
            504,
            "供应商 WebSocket 握手超时，请检查上游 WebSocket 与网络代理".into(),
        )
    })?
}

async fn websocket(
    State(data): State<Runtime>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let mut data = match data.selected().await {
        Ok(data) => data,
        Err(e) => return error(503, &e),
    };
    match authorized(&data, &headers).await {
        Ok(true) => {}
        Ok(false) => return error(401, "本地路由请求凭据无效"),
        Err(e) => return error(500, &e),
    }
    if data.native_openai {
        return error(426, "本地路由使用 HTTP Responses");
    }
    if data.target.protocol() != "openai_responses" {
        return error(501, "该转换供应商不支持 WebSocket");
    }
    data.client =
        match network::async_builder().and_then(|builder| Ok(builder.http1_only().build()?)) {
            Ok(client) => client,
            Err(e) => return error(502, &e.to_string()),
        };
    let upstream = match connect_websocket(&data, &headers).await {
        Ok(stream) => stream,
        Err((status, reason)) => return error(status, &reason),
    };
    ws.max_message_size(MAX_BODY)
        .on_upgrade(move |client| websocket_session(client, upstream, data, headers))
}

fn websocket_error(status: u16, code: &str, message: &str) -> Message {
    Message::Text(json!({"type":"error","status":status,"error":{"type":"cswitch_gateway_error","code":code,"message":message}}).to_string().into())
}

async fn websocket_session(
    mut client: axum::extract::ws::WebSocket,
    mut upstream: UpstreamSocket,
    mut data: Runtime,
    headers: HeaderMap,
) {
    use tokio_tungstenite::tungstenite::{Message as Up, protocol::CloseFrame as UpClose};
    let mut pending = 0usize;
    loop {
        tokio::select! {
            message = client.next() => {
                let Some(Ok(message)) = message else { break; };
                if let Message::Text(text) = &message {
                    let event = serde_json::from_str::<Value>(text).ok();
                    if event.as_ref().is_some_and(|v| v["type"] == "response.create") {
                        if pending == 0 && data.resident {
                            let next = match data.selected().await {
                                Ok(next) => next,
                                Err(e) => { let _ = client.send(websocket_error(503,"route_unavailable",&e)).await; break; }
                            };
                            if data.target.identity() != next.target.identity() {
                                // The old upstream owns its response IDs. Ask Codex to resend full input;
                                // never drop previous_response_id from an incremental request.
                                if event.as_ref().is_some_and(|v| v.get("previous_response_id").is_some_and(|id| !id.is_null())) {
                                    if client.send(websocket_error(400,"previous_response_not_found","线路已切换，请使用完整上下文重新发起请求")).await.is_err() { break; }
                                    continue;
                                }
                                if next.target.protocol() != "openai_responses" {
                                    let _ = client.send(websocket_error(501,"websocket_not_supported","该转换供应商需要使用 HTTP Responses")).await;
                                    break;
                                }
                                match connect_websocket(&next, &headers).await {
                                    Ok(socket) => { upstream = socket; data = next; }
                                    Err((status, e)) => { let _ = client.send(websocket_error(status,"upstream_connect_failed",&e)).await; break; }
                                }
                            }
                        }
                        pending += 1;
                    }
                }
                let closing = matches!(message, Message::Close(_));
                let message = match message {
                    Message::Text(v) => {
                        let text = if data.target.is_official() {
                            sanitize_official_websocket_text(&v)
                        } else { v.to_string() };
                        Up::Text(text.into())
                    }, Message::Binary(v) => Up::Binary(v),
                    Message::Ping(v) => Up::Ping(v), Message::Pong(v) => Up::Pong(v),
                    Message::Close(v) => Up::Close(v.map(|v| UpClose { code: v.code.into(), reason: v.reason.to_string().into() })),
                };
                if upstream.send(message).await.is_err() || closing { break; }
            }
            message = upstream.next() => {
                let Some(Ok(message)) = message else { break; };
                let closing = matches!(message, Up::Close(_));
                let message = match message {
                    Up::Text(v) => {
                        if let Ok(event) = serde_json::from_str::<Value>(&v) {
                            if matches!(event["type"].as_str(), Some("response.completed" | "response.failed" | "response.incomplete" | "error")) { pending = pending.saturating_sub(1); }
                            if !data.target.is_official() && event["type"] == "error" && (event["status"] == 401 || event["status_code"] == 401) {
                                websocket_error(502,"upstream_auth_failed","供应商拒绝 API Key，请检查供应商密钥")
                            } else { Message::Text(v.to_string().into()) }
                        } else { Message::Text(v.to_string().into()) }
                    },
                    Up::Binary(v) => Message::Binary(v), Up::Ping(v) => Message::Ping(v), Up::Pong(v) => Message::Pong(v),
                    Up::Close(v) => Message::Close(v.map(|v| axum::extract::ws::CloseFrame { code: v.code.into(), reason: v.reason.to_string().into() })),
                    Up::Frame(_) => continue,
                };
                if client.send(message).await.is_err() || closing { break; }
            }
        }
    }
}

async fn forward(data: Runtime, headers: HeaderMap, bytes: Bytes) -> Result<Response, String> {
    let provider = data.target.provider()?;
    let key = crate::config::api_key_from_auth(&provider.auth)
        .map_err(|e| e.to_string())?
        .ok_or("供应商缺少 API Key")?;
    if !authorized(&data, &headers).await? {
        return Ok(error(401, "本地路由请求凭据无效"));
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "Responses 请求不是有效 JSON")?;
    let protocol = data.target.protocol().to_string();
    let converted =
        gateway_transform::convert_request(&protocol, &body, provider.output_limits.as_ref())
            .map_err(|e| e.to_string())?;
    let endpoint = provider
        .record
        .inference_endpoint
        .as_deref()
        .ok_or("供应商缺少已探测的推理接口")?;
    let request = data.client.post(endpoint).json(&converted.body);
    let request = if protocol == "anthropic_messages" {
        request
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
    } else {
        request.bearer_auth(key)
    };
    let upstream = request
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    let status = upstream.status();
    if status.as_u16() == 401 {
        return Ok(error(
            502,
            "供应商返回 401：请检查该供应商的 API Key，官方登录凭据保持不变",
        ));
    }
    let is_sse = upstream
        .headers()
        .get("Content-Type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));
    if body["stream"] == true && status.is_success() && is_sse {
        let mut converter =
            sse::Converter::new(&protocol, body["model"].clone(), converted.context);
        let stream = async_stream::stream! {
            yield Ok::<Bytes,std::io::Error>(Bytes::from(converter.start()));
            let mut decoder=sse::Decoder::default();let mut chunks=upstream.bytes_stream();let mut failed=false;
            while let Some(chunk)=chunks.next().await {
                let events=match chunk {Ok(bytes)=>decoder.push(&bytes),Err(_)=>Err("上游连接中断或读取超时".into())};
                match events {
                    Ok(events)=>{for event in events {match converter.push(event){Ok(bytes)=>{if !bytes.is_empty(){yield Ok(Bytes::from(bytes));}},Err(reason)=>{yield Ok(Bytes::from(converter.failed(&reason)));failed=true;break;}}}},
                    Err(reason)=>{yield Ok(Bytes::from(converter.failed(&reason)));failed=true;}
                }
                if failed{break;}
            }
            if !failed {match decoder.finish().and_then(|()|converter.finish()){Ok(bytes)=>yield Ok(Bytes::from(bytes)),Err(reason)=>yield Ok(Bytes::from(converter.failed(&reason)))}}
        };
        return Ok(response(
            status.as_u16(),
            "text/event-stream",
            Body::from_stream(stream),
        ));
    }
    let kind = if is_sse {
        "text/event-stream"
    } else {
        "application/json"
    };
    let mut chunks = upstream.bytes_stream();
    let mut result = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| "读取上游响应失败")?;
        if result.len() + chunk.len() > MAX_BODY {
            return Err("上游响应超过 32 MiB".into());
        }
        result.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Ok(response(
            status.as_u16(),
            "application/json",
            Body::from(gateway_transform::normalize_error(&result).map_err(|e| e.to_string())?),
        ));
    }
    let converted =
        gateway_transform::convert_response(&protocol, kind, &result, &converted.context)
            .map_err(|e| e.to_string())?;
    if body["stream"] == true {
        Ok(response(
            status.as_u16(),
            "text/event-stream",
            Body::from(gateway_transform::response_to_sse(&converted).map_err(|e| e.to_string())?),
        ))
    } else {
        Ok(response(
            status.as_u16(),
            "application/json",
            Body::from(converted.to_string()),
        ))
    }
}

#[cfg(test)]
fn available_port() -> Result<u16, Box<dyn Error>> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}
#[cfg(test)]
fn run_process(home: &Path, provider: &str, port: u16) -> Result<(), Box<dyn Error>> {
    run_server(home, provider, port, state_path(home), false, 0)
}
#[cfg(test)]
mod log_cleanup_tests {
    use super::*;

    fn log(home: &Path, name: &str, age: Duration) -> PathBuf {
        let root = instances(home);
        fs::create_dir_all(&root).unwrap();
        let path = root.join(name);
        let file = fs::File::create(&path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
        path
    }

    #[test]
    fn removes_only_old_strictly_named_orphans_and_preserves_state_entries() {
        let home = tempfile::tempdir().unwrap();
        let old = ORPHAN_LOG_RETENTION * 2;
        let orphan = log(home.path(), "0123456789abcdef0123456789abcdef.log", old);
        let uppercase = log(home.path(), "ABCDEF0123456789ABCDEF0123456789.log", old);
        let active = log(home.path(), "11111111111111111111111111111111.log", old);
        // Presence, not successful parsing or a health probe, protects the log.
        fs::write(active.with_extension("json"), b"not-json").unwrap();
        let state_directory = log(home.path(), "22222222222222222222222222222222.log", old);
        fs::create_dir(state_directory.with_extension("json")).unwrap();
        let names = [
            "gateway.log",
            "0123456789abcdef0123456789abcde.log",
            "0123456789abcdef0123456789abcdef0.log",
            "g123456789abcdef0123456789abcdef.log",
            "44444444444444444444444444444444.LOG",
            "0123456789abcdef0123456789abcdef.log.bak",
        ];
        let unrelated: Vec<_> = names
            .iter()
            .map(|name| log(home.path(), name, old))
            .collect();
        let directory = instances(home.path()).join("33333333333333333333333333333333.log");
        fs::create_dir(&directory).unwrap();

        cleanup_historical_logs(home.path());

        assert!(!orphan.exists());
        assert!(!uppercase.exists());
        assert!(active.exists());
        assert!(state_directory.exists());
        assert!(directory.is_dir());
        assert!(unrelated.iter().all(|path| path.exists()));
    }

    #[test]
    fn preserves_startup_logs_recent_diagnostics_and_future_timestamps() {
        let home = tempfile::tempdir().unwrap();
        let startup = log(
            home.path(),
            "11111111111111111111111111111111.log",
            Duration::ZERO,
        );
        let diagnostic = log(
            home.path(),
            "22222222222222222222222222222222.log",
            ORPHAN_LOG_RETENTION / 2,
        );
        let future = log(
            home.path(),
            "33333333333333333333333333333333.log",
            Duration::ZERO,
        );
        fs::File::options()
            .write(true)
            .open(&future)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(SystemTime::now() + ORPHAN_LOG_RETENTION))
            .unwrap();
        cleanup_historical_logs(home.path());
        assert!(startup.exists());
        assert!(diagnostic.exists());
        assert!(future.exists());
    }

    #[test]
    fn restore_and_stop_cleanup_without_requiring_an_active_route() {
        let home = tempfile::tempdir().unwrap();
        let orphan = log(
            home.path(),
            "11111111111111111111111111111111.log",
            ORPHAN_LOG_RETENTION * 2,
        );
        restore_resident(home.path()).unwrap();
        assert!(!orphan.exists());
        let orphan = log(
            home.path(),
            "22222222222222222222222222222222.log",
            ORPHAN_LOG_RETENTION * 2,
        );
        stop(home.path()).unwrap();
        assert!(!orphan.exists());
    }

    #[test]
    fn preparing_gateway_cleans_history_but_preserves_failed_start_diagnostics() {
        let home = tempfile::tempdir().unwrap();
        let orphan = log(
            home.path(),
            "11111111111111111111111111111111.log",
            ORPHAN_LOG_RETENTION * 2,
        );
        assert!(
            prepare_with_executable(
                home.path(),
                "fixture",
                &home.path().join("missing-executable")
            )
            .is_err()
        );
        assert!(!orphan.exists());
        let logs: Vec<_> = fs::read_dir(instances(home.path()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .collect();
        assert_eq!(logs.len(), 1, "keep the new failed-start diagnostic");
        cleanup_historical_logs(home.path());
        assert!(logs[0].exists());
    }

    #[test]
    fn missing_or_invalid_cleanup_directory_is_non_fatal() {
        let home = tempfile::tempdir().unwrap();
        cleanup_historical_logs(home.path());
        fs::create_dir_all(home.path().join("cswitch-profiles")).unwrap();
        fs::write(instances(home.path()), b"not a directory").unwrap();
        cleanup_historical_logs(home.path());
        restore_resident(home.path()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn locked_log_does_not_prevent_other_cleanup_or_stopping() {
        use std::os::windows::fs::OpenOptionsExt;
        let home = tempfile::tempdir().unwrap();
        let locked = log(
            home.path(),
            "11111111111111111111111111111111.log",
            ORPHAN_LOG_RETENTION * 2,
        );
        let orphan = log(
            home.path(),
            "22222222222222222222222222222222.log",
            ORPHAN_LOG_RETENTION * 2,
        );
        let _handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&locked)
            .unwrap();
        stop(home.path()).unwrap();
        assert!(locked.exists());
        assert!(!orphan.exists());
    }

    #[cfg(unix)]
    #[test]
    fn preserves_log_symlinks_and_logs_with_dangling_state_symlinks() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let target = log(home.path(), "target.txt", ORPHAN_LOG_RETENTION * 2);
        let link = instances(home.path()).join("11111111111111111111111111111111.log");
        symlink(&target, &link).unwrap();
        let protected = log(
            home.path(),
            "22222222222222222222222222222222.log",
            ORPHAN_LOG_RETENTION * 2,
        );
        symlink(home.path().join("absent"), protected.with_extension("json")).unwrap();
        cleanup_historical_logs(home.path());
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
        assert!(target.exists());
        assert!(protected.exists());
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    #[test]
    fn startup_child_fixture() {
        // A child test process, isolated by its own environment rather than a global test setting.
        if std::env::var_os("CSWITCH_TEST_STARTUP_CHILD").is_some() {
            thread::sleep(Duration::from_secs(30));
        }
    }
    #[test]
    fn malformed_startup_state_reaps_child_and_removes_state() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("broken.json");
        fs::write(&path, b"not-json").unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "gateway::lifecycle_tests::startup_child_fixture",
                "--nocapture",
            ])
            .env("CSWITCH_TEST_STARTUP_CHILD", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let child = command.spawn().unwrap();
        let pid = sysinfo::Pid::from_u32(child.id());
        let result = await_started(
            home.path(),
            "fixture",
            path.clone(),
            &home.path().join("fixture.log"),
            child,
        );
        assert!(result.is_err());
        assert!(!path.exists());
        let mut system = sysinfo::System::new();
        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
        assert!(
            system.process(pid).is_none(),
            "startup error leaked a child process"
        );
    }
    #[test]
    fn ignores_normal_desktop_arguments() {
        assert!(!run_from_args(["cswitch".into()]).unwrap());
    }
    #[test]
    fn rejects_incomplete_gateway_arguments() {
        assert!(run_from_args(["cswitch".into(), "--cswitch-gateway".into()]).is_err());
    }
    #[test]
    fn does_not_kill_reused_pid() {
        let home = tempfile::tempdir().unwrap();
        let path = state_path(home.path());
        let state = GatewayState {
            pid: std::process::id(),
            port: 1,
            provider_id: "test".into(),
            token: "fixture".into(),
            started: 1,
            resident: false,
            owner_pid: 0,
            executable: std::env::current_exe().unwrap(),
        };
        write_state(&path, &state).unwrap();
        assert!(
            stop_state(&path, &state)
                .unwrap_err()
                .to_string()
                .contains("身份")
        );
    }
}
#[cfg(test)]
mod integration_tests {
    use super::*;
    use reqwest::blocking::Client;
    use tempfile::tempdir;
    use tiny_http::{Header, Response, Server};

    fn start_gateway(home: &Path, id: &str) -> (GatewayState, thread::JoinHandle<()>) {
        let root = home.to_owned();
        let id = id.to_owned();
        let handle = thread::spawn(move || run_process(&root, &id, 0).expect("run gateway"));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(state) = read_state(&state_path(home))
                && health_check(&state)
            {
                return (state, handle);
            }
            assert!(Instant::now() < deadline, "gateway start timed out");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn save_anthropic(store: &ProfileStore, name: &str, base: &str, limit: u64) -> ProviderRecord {
        store
            .save_provider_with_routing(
                None,
                name,
                base,
                br#"{"OPENAI_API_KEY":"fixture-key"}"#,
                Some(
                    &serde_json::to_vec(
                        &json!({"models":[{"slug":"vendor/model","max_output_tokens":limit}]}),
                    )
                    .unwrap(),
                ),
                "anthropic_messages",
                "local",
                Some(&format!("{base}/v1/messages")),
                b"",
            )
            .unwrap()
    }

    #[test]
    fn anthropic_snapshot_reuses_the_index_without_sharing_limits_between_providers() {
        let home = tempdir().unwrap();
        let routes = Routes::new(home.path());
        let first = save_anthropic(&routes.store, "first", "http://localhost", 8192);
        let second = save_anthropic(&routes.store, "second", "http://localhost", 32768);
        let a = routes.provider(&first.id).unwrap();
        assert!(Arc::ptr_eq(&a, &routes.provider(&first.id).unwrap()));
        let b = routes.provider(&second.id).unwrap();
        for (route, expected) in [(a, 8192), (b, 32768)] {
            let limits = route.output_limits.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(limits["vendor/model"], expected);
        }
    }

    #[test]
    fn local_gateway_forwards_anthropic_limits_and_picks_up_catalog_refreshes() {
        let home = tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let upstream = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", upstream.server_addr());
        let provider = save_anthropic(&store, "Messages", &base, 8192);
        let (state, gateway) = start_gateway(home.path(), &provider.id);
        let received = thread::spawn(move || {
            for (model, expected) in [
                ("vendor/model", 8192),
                ("vendor/model", 256),
                ("unknown", 512),
                ("vendor/model", 32768),
            ] {
                let mut request = upstream
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/v1/messages");
                let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
                assert_eq!(body["model"], model);
                assert_eq!(body["max_tokens"], expected);
                assert!(body.get("max_output_tokens").is_none());
                request.respond(Response::from_string(
                    r#"{"id":"msg_1","model":"vendor/model","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#,
                )).unwrap();
            }
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let post = |body: Value| {
            client
                .post(format!("{}/responses", local_base_url(state.port)))
                .bearer_auth("fixture-key")
                .json(&body)
                .send()
                .unwrap()
        };
        let missing = post(json!({"model":"model", "input":"hello"}));
        assert!(!missing.status().is_success());
        assert!(missing.text().unwrap().contains("max_output_tokens"));
        let body = json!({"model":"vendor/model", "input":"hello"});
        assert!(post(body.clone()).status().is_success());
        assert!(
            post(json!({"model":"vendor/model", "input":"hello", "max_output_tokens":256}))
                .status()
                .is_success()
        );
        assert!(
            post(json!({"model":"unknown", "input":"hello", "max_output_tokens":512}))
                .status()
                .is_success()
        );
        let updated = store
            .update_provider_catalog(
                &provider.id,
                br#"{"models":[{"slug":"vendor/model","max_output_tokens":32768}]}"#,
            )
            .unwrap();
        assert_eq!(updated.generation, provider.generation);
        assert!(post(body).status().is_success());
        stop(home.path()).unwrap();
        gateway.join().unwrap();
        received.join().unwrap();
    }

    #[test]
    fn local_gateway_converts_a_streaming_tool_call_end_to_end() {
        let directory = tempdir().expect("tempdir");
        let upstream = Server::http("127.0.0.1:0").expect("upstream server");
        let upstream_address = upstream.server_addr();
        let upstream_handle = thread::spawn(move || {
            let mut request = upstream.recv().expect("upstream request");
            assert_eq!(request.url(), "/chat/completions");
            assert_eq!(
                request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv("Authorization"))
                    .map(|header| header.value.as_str()),
                Some("Bearer fixture-key")
            );
            let mut body = String::new();
            request
                .as_reader()
                .read_to_string(&mut body)
                .expect("read upstream request");
            let body: Value = serde_json::from_str(&body).expect("parse upstream request");
            assert_eq!(body["messages"][0]["role"], "user");
            assert_eq!(body["tools"][0]["function"]["name"], "shell");
            assert!(body.get("max_tokens").is_none());
            request
                .respond(
                    Response::from_string(
                        r#"{"id":"chat_1","model":"fixture-model","choices":[{"message":{"tool_calls":[{"id":"call_1","function":{"name":"shell","arguments":"{\"command\":\"pwd\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7}}"#,
                    )
                    .with_header(
                        Header::from_bytes("Content-Type", "application/json")
                            .expect("content type"),
                    ),
                )
                .expect("respond upstream");
        });

        let endpoint = format!("http://{upstream_address}/chat/completions");
        let auth = serde_json::to_vec(&json!({"OPENAI_API_KEY": "fixture-key"})).unwrap();
        let provider = ProfileStore::new(directory.path())
            .save_provider_with_routing(
                None,
                "Chat 上游",
                &format!("http://{upstream_address}"),
                &auth,
                Some(br#"{"models":[{"slug":"fixture-model","max_output_tokens":8192}]}"#),
                "openai_chat",
                "local",
                Some(&endpoint),
                b"",
            )
            .expect("save provider");

        let (state, gateway_handle) = start_gateway(directory.path(), &provider.id);

        let response = Client::new()
            .post(format!("http://127.0.0.1:{}/v1/responses", state.port))
            .bearer_auth("fixture-key")
            .json(&json!({
                "model": "fixture-model",
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "run pwd"}]}],
                "tools": [{"type": "function", "name": "shell", "parameters": {"type": "object"}}],
                "stream": true
            }))
            .send()
            .expect("gateway request");
        assert!(response.status().is_success());
        let events = response.text().expect("gateway response");
        assert!(events.contains("event: response.function_call_arguments.done"));
        assert!(events.contains("\"call_id\":\"call_1\""));
        assert!(events.contains("event: response.completed"));

        stop(directory.path()).expect("stop gateway");
        gateway_handle.join().expect("join gateway");
        upstream_handle.join().expect("join upstream");
    }
}

#[cfg(test)]
mod streaming_integration_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::mpsc;
    #[test]
    fn delayed_upstream_streams_early_and_does_not_block_a_second_request() {
        let home = tempfile::tempdir().unwrap();
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/chat/completions", upstream.local_addr().unwrap());
        let (release_tx, release_rx) = mpsc::channel();
        let upstream_thread = thread::spawn(move || {
            let (mut first, _) = upstream.accept().unwrap();
            first
                .set_read_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            read_request(&mut first);
            first.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            first.write_all(b"data: {\"id\":\"chat_first\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"early-text\"}}]}\n\n").unwrap();
            first.flush().unwrap();
            let (mut second, _) = upstream.accept().unwrap();
            read_request(&mut second);
            second.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"id\":\"chat_second\",\"choices\":[{\"message\":{\"content\":\"second completed\"},\"finish_reason\":\"stop\"}]}").unwrap();
            drop(second);
            release_rx.recv_timeout(Duration::from_secs(8)).unwrap();
            first.write_all(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n").unwrap();
        });
        let auth = serde_json::to_vec(&json!({"OPENAI_API_KEY":"fixture-key"})).unwrap();
        let provider = ProfileStore::new(home.path())
            .save_provider_with_routing(
                None,
                "test",
                "http://localhost",
                &auth,
                None,
                "openai_chat",
                "local",
                Some(&endpoint),
                b"",
            )
            .unwrap();
        let port = available_port().unwrap();
        let root = home.path().to_path_buf();
        let server = thread::spawn(move || run_process(&root, &provider.id, port).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        let state = loop {
            if let Ok(state) = read_state(&state_path(home.path()))
                && health_check(&state)
            {
                break state;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        };
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(6))
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{}/v1/responses", state.port);
        let first = client
            .post(&url)
            .bearer_auth("fixture-key")
            .json(&json!({"model":"test","input":"first","stream":true}))
            .send()
            .unwrap();
        let mut reader = BufReader::new(first);
        let mut line = String::new();
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line.contains("early-text") {
                break;
            }
        }
        assert!(
            health_check(&state),
            "health is served while inference is pending"
        );
        let second = client
            .post(&url)
            .bearer_auth("fixture-key")
            .json(&json!({"model":"test","input":"second","stream":false}))
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert!(second.contains("second completed"));
        release_tx.send(()).unwrap();
        let mut tail = String::new();
        reader.read_to_string(&mut tail).unwrap();
        assert!(tail.contains("response.completed"));
        stop(home.path()).unwrap();
        server.join().unwrap();
        upstream_thread.join().unwrap();
    }
    fn read_request(stream: &mut std::net::TcpStream) {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let mut length = 0;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
    }
}

#[cfg(test)]
mod process_integration_tests {
    use super::*;

    #[test]
    #[ignore = "uses CSWITCH_TEST_BINARY; verifies application-owned relay lifetime"]
    fn resident_stops_when_its_owner_pipe_closes() {
        let home = tempfile::tempdir().unwrap();
        let mut prepared = prepare_resident(home.path(), "openai", 0).unwrap();
        let state = prepared.state.clone();
        let path = prepared.process.as_ref().unwrap().path.clone();
        let lifetime = prepared
            .process
            .as_mut()
            .unwrap()
            .child
            .as_mut()
            .unwrap()
            .stdin
            .take();
        assert!(lifetime.is_some());
        assert!(prepared.commit().is_empty());
        assert!(health_check(&state));
        drop(lifetime);
        let deadline = Instant::now() + Duration::from_secs(5);
        while path.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !path.exists(),
            "relay must leave with its owning application"
        );
        assert!(!health_check(&state));
    }
    #[test]
    #[ignore = "uses CSWITCH_TEST_BINARY; includes an upstream handshake timeout"]
    fn upstream_auth_and_handshake_failures_do_not_refresh_official_login() {
        use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
        let home = tempfile::tempdir().unwrap();
        let official = br#"{"tokens":{"access_token":"official-fixture"}}"#;
        fs::write(home.path().join("auth.json"), official).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        let provider = ProfileStore::new(home.path())
            .save_provider_with_routing(
                None,
                "fixture",
                &address,
                br#"{"OPENAI_API_KEY":"provider-fixture"}"#,
                None,
                "openai_responses",
                "direct",
                Some(&format!("{address}/v1/responses")),
                b"",
            )
            .unwrap();
        let task = thread::spawn(move || {
            for _ in 0..2 {
                let request = server
                    .recv_timeout(Duration::from_secs(15))
                    .unwrap()
                    .unwrap();
                assert!(
                    request
                        .headers()
                        .iter()
                        .any(|h| h.field.equiv("Authorization")
                            && h.value.as_str() == "Bearer provider-fixture")
                );
                request
                    .respond(
                        tiny_http::Response::from_string("provider key rejected")
                            .with_status_code(401),
                    )
                    .unwrap();
            }
            let request = server
                .recv_timeout(Duration::from_secs(15))
                .unwrap()
                .unwrap();
            thread::sleep(Duration::from_secs(11));
            drop(request);
        });
        let prepared = prepare_official(home.path(), &provider.id).unwrap();
        let base = local_base_url(prepared.port());
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(14))
            .build()
            .unwrap();
        let response = client
            .post(format!("{base}/responses"))
            .bearer_auth("official-fixture")
            .body("{}")
            .send()
            .unwrap();
        assert_eq!(response.status().as_u16(), 502);
        assert!(response.text().unwrap().contains("API Key"));
        for status in [502, 504] {
            let mut request = format!("{base}/responses")
                .replacen("http:", "ws:", 1)
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert("Authorization", "Bearer official-fixture".parse().unwrap());
            let start = Instant::now();
            let result = tungstenite::connect(request);
            assert!(
                matches!(result, Err(tungstenite::Error::Http(r)) if r.status().as_u16()==status)
            );
            assert!(start.elapsed() < Duration::from_secs(14));
        }
        assert_eq!(fs::read(home.path().join("auth.json")).unwrap(), official);
        task.join().unwrap();
        drop(prepared);
    }

    #[test]
    #[ignore = "uses CSWITCH_TEST_BINARY; verifies a real stream idle beyond 120 seconds"]
    fn upstream_reasoning_stream_survives_the_old_relay_idle_limit() {
        use std::io::{Read, Write};
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("auth.json"),
            br#"{"tokens":{"access_token":"official-fixture"}}"#,
        )
        .unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.local_addr().unwrap());
        let provider = ProfileStore::new(home.path())
            .save_provider_with_routing(
                None,
                "fixture",
                &address,
                br#"{"OPENAI_API_KEY":"provider-fixture"}"#,
                None,
                "openai_responses",
                "direct",
                Some(&format!("{address}/responses")),
                b"",
            )
            .unwrap();
        let task = thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let mut bytes = [0; 8192];
            assert!(stream.read(&mut bytes).unwrap() > 0);
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: thinking\n\n").unwrap();
            thread::sleep(Duration::from_secs(125));
            stream
                .write_all(
                    b"event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n",
                )
                .unwrap();
        });
        let prepared = prepare_official(home.path(), &provider.id).unwrap();
        let response = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(145))
            .build()
            .unwrap()
            .post(format!("{}/responses", local_base_url(prepared.port())))
            .bearer_auth("official-fixture")
            .body("{}")
            .send()
            .unwrap();
        assert!(response.text().unwrap().contains("response.completed"));
        task.join().unwrap();
        drop(prepared);
    }

    #[test]
    #[ignore = "uses the separately built desktop executable; run with CSWITCH_TEST_BINARY"]
    fn staged_gateway_rollback_keeps_original_port_and_credentials() {
        let binary =
            PathBuf::from(std::env::var_os("CSWITCH_TEST_BINARY").expect("CSWITCH_TEST_BINARY"));
        let home = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(home.path());
        let first = store
            .save_provider_with_routing(
                None,
                "first",
                "http://localhost",
                br#"{"OPENAI_API_KEY":"first-key"}"#,
                None,
                "openai_chat",
                "local",
                Some("http://127.0.0.1:1/chat/completions"),
                b"",
            )
            .unwrap();
        let second = store
            .save_provider_with_routing(
                None,
                "second",
                "http://localhost",
                br#"{"OPENAI_API_KEY":"second-key"}"#,
                None,
                "openai_chat",
                "local",
                Some("http://127.0.0.1:1/chat/completions"),
                b"",
            )
            .unwrap();
        let a = prepare_with_executable(home.path(), &first.id, &binary).unwrap();
        let old_port = a.port();
        let state = a.state.clone();
        a.commit();
        let b = prepare_with_executable(home.path(), &second.id, &binary).unwrap();
        assert_ne!(old_port, b.port());
        assert!(health_check(&state));
        drop(b);
        assert!(health_check(&state));
        assert_eq!(states(home.path()).unwrap().len(), 1);
        let c = prepare_with_executable(home.path(), &second.id, &binary).unwrap();
        let active = c.state.clone();
        assert!(c.commit().is_empty());
        assert!(health_check(&active));
        assert!(!health_check(&state));
        let malformed = instances(home.path()).join("broken.json");
        fs::write(&malformed, b"not-json").unwrap();
        let error = stop(home.path()).unwrap_err().to_string();
        assert!(error.contains("broken.json"));
        assert!(
            !health_check(&active),
            "one corrupt state must not leave valid gateways running"
        );
        assert!(malformed.exists(), "keep corrupt state for diagnosis");
        fs::remove_file(malformed).unwrap();
        assert!(states(home.path()).unwrap().is_empty());
    }
}
