pub mod agent_config;
pub mod agents;
pub mod bridge;
pub mod codex_catalog;
pub mod codex_launch;
pub mod codex_session_visibility;
pub mod dream_skin;
pub mod kiro_idc;
pub mod kiro_sidecar;
pub mod management;
pub mod native_oauth;
pub mod proxy_download;
pub mod quota;
pub mod scheduler;
pub mod tunnel;
pub mod usage_store;

use std::{
    fs,
    io::{Read as _, Write as _},
    net::{TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use management::{ManagementApiClient, ManagementApiError};
use quotio_types::{
    default_available_models, default_providers, mask_secret, AccountAuthHealth, AccountQuota,
    AccountSummaryRow, AgentBackupFile, AgentConfigMode, AgentConfigStorageOption,
    AgentConfigurationRequest, AgentConfigurationResult, AgentSetupMode, ApiKeyBinding,
    ApiKeyEntry, AppSettings, AppState, AuthFile, AvailableModel, ConnectionMode, CredentialStatus,
    FallbackConfigAction, FallbackConfiguration, FallbackEntry, FallbackEntryMoveDirection,
    FallbackRouteState, FallbackRuntimeState, ManagementSnapshot, MigrationPhase, ModelPrice,
    ModelSlot, PlatformInfo, ProxyHealthState, ProxyPlatformResourceStatus, ProxyResourceStatus,
    ProxyState, ProxyStatusKind, RequestStats, RoutingStrategy, SavedAgentConfiguration,
    UsageAggregate, UsageChartBucket, UsageFilterOptions, UsageModelBreakdownRow, UsageQuery,
    UsageTimeSeriesPoint, VirtualModel,
};
use usage_store::UsageStore;
use uuid::Uuid;

#[derive(Debug)]
pub enum ProxyCoreError {
    Io {
        context: &'static str,
        source: std::io::Error,
    },
    StartupFailed(String),
    StopFailed(String),
}

impl std::fmt::Display for ProxyCoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { context, source } => write!(formatter, "{}: {}", context, source),
            Self::StartupFailed(message) | Self::StopFailed(message) => {
                write!(formatter, "{}", message)
            }
        }
    }
}

impl std::error::Error for ProxyCoreError {}

#[derive(Debug)]
pub enum ManagementCoreError {
    Unavailable(String),
    Api(ManagementApiError),
}

impl std::fmt::Display for ManagementCoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(message) => write!(formatter, "{}", message),
            Self::Api(error) => write!(formatter, "{}", error),
        }
    }
}

impl std::error::Error for ManagementCoreError {}

impl From<ManagementApiError> for ManagementCoreError {
    fn from(error: ManagementApiError) -> Self {
        Self::Api(error)
    }
}

/// Serialize process-wide agent configuration mutations targeting HOME files.
/// Callers that also need `AppCore` must acquire the core mutex first.
static AGENT_CONFIG_IO_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
static AGENT_CONFIG_LOCK_ATTEMPT_SENDER: Mutex<
    Option<std::sync::mpsc::Sender<std::thread::ThreadId>>,
> = Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_agent_config_lock_attempt_sender_for_test(
    sender: Option<std::sync::mpsc::Sender<std::thread::ThreadId>>,
) -> Option<std::sync::mpsc::Sender<std::thread::ThreadId>> {
    let mut guard = AGENT_CONFIG_LOCK_ATTEMPT_SENDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::replace(&mut *guard, sender)
}

#[cfg(test)]
fn notify_agent_config_lock_attempt_for_test() {
    let sender = AGENT_CONFIG_LOCK_ATTEMPT_SENDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(sender) = sender {
        let _ = sender.send(std::thread::current().id());
    }
}

pub(crate) fn with_agent_config_io_lock<T>(operation: impl FnOnce() -> T) -> T {
    #[cfg(test)]
    notify_agent_config_lock_attempt_for_test();

    let _guard = AGENT_CONFIG_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    operation()
}

fn io_error(context: &'static str, source: std::io::Error) -> ProxyCoreError {
    ProxyCoreError::Io { context, source }
}

pub struct AppCore {
    settings: AppSettings,
    proxy: ProxyLifecycle,
    management_snapshot: ManagementSnapshot,
    fallback: FallbackConfiguration,
    fallback_runtime: FallbackRuntimeState,
    quotas: Vec<AccountQuota>,
    /// Persistent request-level usage history (SQLite). Shared with the
    /// background collector that drains the proxy's usage queue.
    usage_store: Arc<UsageStore>,
    credential_error: Option<String>,
    /// 当前 Codex 一键启动会话（启动时建立，停止/关软件时还原成启动前的样子）。
    codex_session: Option<codex_launch::CodexSession>,
    /// 会话代数：每次启动 +1。监控的进程探测在锁外执行，
    /// 写回结果时校验代数，期间停止/重启过就丢弃这次探测。
    codex_session_generation: u64,
    /// 当前在跑的启动方案 id（与 codex_session 同生命周期；停止/自动退出时清空）。
    codex_active_profile_id: Option<String>,
    /// 当前 Codex 会话绑定的账号 key（与 session/profile 同生命周期）。
    codex_active_account_key: Option<String>,
    /// 上一次磁盘清理未完成；保留身份并让 Start/Stop 继续进入清理重试。
    codex_cleanup_pending: bool,
    /// 每个服务商的调度状态。
    schedulers: std::collections::HashMap<String, ProviderSchedulerState>,
}

struct ProviderSchedulerState {
    current: Option<(String, Instant)>,
    target_label: Option<String>,
    current_reset_at: Option<i64>,
    standby_count: u32,
    failure_recheck_at: Option<Instant>,
    /// 当前目标号「非鉴权」连续失败计数(5xx / 网络抖动等)。累计到阈值才切换,
    /// 期间出现一次成功即清零;鉴权失败(401/403)不走计数、直接切。
    consecutive_target_failures: u32,
    /// 账号 key → 因额度耗尽(余量 ≤ 3%)被踢出可选集的账号。带迟滞:余量回到
    /// > 5%(刷新后)才移除。避免在阈值边界反复横跳。
    exhausted: std::collections::HashSet<String>,
    /// 上一轮算出的请求顺序(给前端画徽章;每次 reconcile 刷新)。
    order: Vec<quotio_types::SchedulerOrderItem>,
}

/// Codex 监控的进程探测目标。由 [`AppCore::codex_monitor_probe`] 在锁内产出，
/// [`CodexMonitorProbe::run`] 在锁外执行（会 spawn tasklist，几十毫秒），
/// 结果再经 [`AppCore::codex_monitor_apply`] 写回。
#[derive(Debug, Clone, Copy)]
pub enum CodexMonitorProbe {
    /// 按进程名查 Codex 桌面应用（App 模式）。
    AppByName,
    /// 按 pid 查启动的终端进程（CLI 模式）。
    CliByPid(u32),
}

impl CodexMonitorProbe {
    /// 执行实际的进程探测。调用方应在不持有 core 锁时调用。
    pub fn run(&self) -> bool {
        match self {
            CodexMonitorProbe::AppByName => codex_launch::codex_app_process_running(),
            CodexMonitorProbe::CliByPid(pid) => codex_launch::process_alive(*pid),
        }
    }
}

fn codex_launch_account(
    profile: &quotio_types::CodexLaunchProfile,
    keep_login_once: bool,
) -> Result<Option<&str>, ManagementCoreError> {
    if keep_login_once || profile.keep_codex_login {
        return Ok(None);
    }
    let key = profile.bound_account.trim();
    if key.is_empty() {
        return Err(ManagementCoreError::Unavailable(
            "请先编辑方案，选择保留 Codex 当前登录或绑定一个账号".to_string(),
        ));
    }
    Ok(Some(key))
}

fn recovered_codex_runtime(
    state: Option<codex_launch::CodexLaunchSessionState>,
) -> (
    Option<codex_launch::CodexSession>,
    Option<String>,
    Option<String>,
) {
    match state {
        Some(state) if state.phase == codex_launch::CodexLaunchPhase::Running => {
            // Persisted PIDs are never safe across process restart: the OS may have reused them.
            let session = codex_launch::CodexSession::recovered(&state.launch_mode);
            (Some(session), Some(state.profile_id), state.account_key)
        }
        None => (None, None, None),
        Some(_) => (None, None, None),
    }
}

fn codex_monitor_observation_requires_cleanup(
    session: &mut codex_launch::CodexSession,
    alive: bool,
) -> bool {
    if alive {
        session.recovered = false;
        session.seen_running = true;
        session.miss_count = 0;
        return false;
    }

    if !session.seen_running && !session.recovered {
        return false;
    }
    session.miss_count = session.miss_count.saturating_add(1);
    session.miss_count >= 2
}

fn codex_cleanup_completed(cleanup: &Result<usize, ManagementCoreError>) -> bool {
    cleanup.is_ok()
}

fn cleanup_managed_codex_runtime_unlocked() -> Result<usize, String> {
    // Dream Skin and the managed Codex backup are two halves of the same launch
    // transaction. Always attempt both cleanups so a failure in the injector
    // teardown cannot leave auth/config restoration or login-only reconciliation
    // permanently blocked (and vice versa).
    let dream_skin_cleanup = dream_skin::cleanup_if_present();
    let codex_cleanup = codex_launch::cleanup_managed_codex_disk_state_unlocked();

    match (dream_skin_cleanup, codex_cleanup) {
        (Ok(_), Ok(released)) => Ok(released),
        (Err(error), Ok(_)) => Err(format!("清理 Dream Skin 失败：{error}")),
        (Ok(_), Err(error)) => Err(error),
        (Err(dream_skin_error), Err(codex_error)) => Err(format!(
            "{codex_error}\n清理 Dream Skin 失败：{dream_skin_error}"
        )),
    }
}

fn apply_codex_cleanup_outcome(
    cleanup: &Result<usize, ManagementCoreError>,
    profile_id: &mut Option<String>,
    account_key: &mut Option<String>,
    cleanup_pending: &mut bool,
) -> bool {
    let completed = codex_cleanup_completed(cleanup);
    if completed {
        profile_id.take();
        account_key.take();
        *cleanup_pending = false;
    } else {
        *cleanup_pending = true;
    }
    completed
}

fn prepared_codex_runtime_after_cleanup(
    state: codex_launch::CodexLaunchSessionState,
    cleanup: &Result<usize, ManagementCoreError>,
) -> (
    Option<codex_launch::CodexSession>,
    Option<String>,
    Option<String>,
    bool,
) {
    debug_assert_eq!(state.phase, codex_launch::CodexLaunchPhase::Prepared);
    let mut profile_id = Some(state.profile_id);
    let mut account_key = state.account_key;
    let mut cleanup_pending = false;
    apply_codex_cleanup_outcome(
        cleanup,
        &mut profile_id,
        &mut account_key,
        &mut cleanup_pending,
    );
    (None, profile_id, account_key, cleanup_pending)
}

fn codex_runtime_satisfies_start(
    session: Option<&codex_launch::CodexSession>,
    cleanup_pending: bool,
    active_profile_id: Option<&str>,
    requested_profile_id: &str,
) -> bool {
    if cleanup_pending || active_profile_id != Some(requested_profile_id) {
        return false;
    }
    session.is_some_and(|session| !(session.recovered && session.launch_mode == "cli"))
}

fn proxy_needs_start(status: &ProxyStatusKind) -> bool {
    !matches!(status, ProxyStatusKind::Running)
}

fn validate_proxy_running(proxy: &ProxyState) -> Result<(), ManagementCoreError> {
    if matches!(&proxy.status, ProxyStatusKind::Running) {
        Ok(())
    } else {
        Err(ManagementCoreError::Unavailable(format!(
            "启动代理失败：{}",
            proxy.message
        )))
    }
}

#[cfg(test)]
fn initial_codex_runtime() -> (
    Option<codex_launch::CodexSession>,
    Option<String>,
    Option<String>,
    bool,
) {
    let (session, profile_id, account_key) = recovered_codex_runtime(None);
    (session, profile_id, account_key, false)
}

#[cfg(not(test))]
fn initial_codex_runtime() -> (
    Option<codex_launch::CodexSession>,
    Option<String>,
    Option<String>,
    bool,
) {
    match codex_launch::load_launch_backup_status_unlocked() {
        Ok(codex_launch::LaunchBackupStatus::Missing) => {
            let cleanup_pending = match codex_launch::reconcile_login_only_markers_unlocked(None) {
                Ok(_) => false,
                Err(error) => {
                    eprintln!("[startup] cleanup stale Codex login-only markers failed: {error}");
                    true
                }
            };
            let (session, profile_id, account_key) = recovered_codex_runtime(None);
            (session, profile_id, account_key, cleanup_pending)
        }
        Ok(codex_launch::LaunchBackupStatus::Legacy) => {
            let (session, profile_id, account_key) = recovered_codex_runtime(None);
            (session, profile_id, account_key, false)
        }
        Ok(codex_launch::LaunchBackupStatus::Managed(state))
            if state.phase == codex_launch::CodexLaunchPhase::Prepared =>
        {
            // Prepared means the launch transaction never committed. Roll it back immediately,
            // regardless of keep_proxy_on_exit, and never trust its persisted pid.
            codex_launch::close_codex_app();
            thread::sleep(Duration::from_millis(400));
            let cleanup =
                cleanup_managed_codex_runtime_unlocked().map_err(ManagementCoreError::Unavailable);
            if let Err(error) = &cleanup {
                eprintln!("[startup] rollback prepared Codex launch failed: {error}");
            }
            prepared_codex_runtime_after_cleanup(state, &cleanup)
        }
        Ok(codex_launch::LaunchBackupStatus::Managed(state)) => {
            let cleanup_pending = match codex_launch::reconcile_login_only_markers_unlocked(
                state.account_key.as_deref(),
            ) {
                Ok(_) => false,
                Err(error) => {
                    eprintln!("[startup] reconcile Codex login-only markers failed: {error}");
                    true
                }
            };
            let (session, profile_id, account_key) = recovered_codex_runtime(Some(state));
            (session, profile_id, account_key, cleanup_pending)
        }
        Err(error) => {
            eprintln!("[startup] load Codex launch backup failed: {error}");
            let (session, profile_id, account_key) = recovered_codex_runtime(None);
            (session, profile_id, account_key, true)
        }
    }
}

impl Default for AppCore {
    fn default() -> Self {
        let had_settings_file = settings_path().exists();
        let mut settings = read_settings().unwrap_or_default();
        let before_migrations = settings.clone();
        migrate_codex_profiles(&mut settings);
        let mut credential_error = migrate_remote_management_key(&mut settings);
        let (management_key, local_credential_error) = load_or_create_local_management_key();
        if credential_error.is_none() {
            credential_error = local_credential_error;
        } else if let Some(local_error) = local_credential_error {
            credential_error = credential_error.map(|error| format!("{} {}", error, local_error));
        }
        // 旧逻辑启动时无条件把整份 settings.json 重写一遍；一旦解析/迁移过程中
        // codex_profiles 被临时看成空数组，就会把用户的启动方案永久覆盖掉。
        //
        // 现在只在首次创建配置或确有迁移(remote key / 旧 codex_* 平铺字段)时落盘；
        // 并且写入走 merge + codex_profiles 防清空保护。
        let should_persist_settings = !had_settings_file || settings != before_migrations;
        if should_persist_settings {
            if let Err(error) = write_settings(&settings) {
                let message = format!("无法保存应用设置：{}", error);
                credential_error = Some(match credential_error {
                    Some(existing) => format!("{} {}", existing, message),
                    None => message,
                });
            }
        }
        let (
            codex_session,
            codex_active_profile_id,
            codex_active_account_key,
            codex_cleanup_pending,
        ) = initial_codex_runtime();
        let codex_session_generation = if codex_session.is_some() { 1 } else { 0 };
        Self {
            proxy: ProxyLifecycle::new(&settings, management_key),
            settings,
            management_snapshot: ManagementSnapshot::default(),
            fallback: read_fallback_configuration().unwrap_or_default(),
            fallback_runtime: FallbackRuntimeState::default(),
            quotas: Vec::new(),
            usage_store: open_usage_store(),
            credential_error,
            codex_session,
            codex_session_generation,
            codex_active_profile_id,
            codex_active_account_key,
            codex_cleanup_pending,
            schedulers: std::collections::HashMap::new(),
        }
    }
}

impl AppCore {
    pub fn app_state(&mut self) -> AppState {
        // 商店更新会移除旧版本目录。刷新时自动修复已保存的商店路径，保留自定义安装路径。
        #[cfg(target_os = "windows")]
        if codex_launch::is_windowsapps_path(Path::new(self.settings.codex_app_path.trim())) {
            let _ = self.resolve_codex_app_path(codex_launch::detect_codex_app_path_cached);
        }
        self.proxy.refresh(&self.settings);
        self.state_snapshot()
    }

    pub fn platform_info(&self) -> PlatformInfo {
        quotio_platform::platform_info()
    }

    pub fn save_settings(
        &mut self,
        mut settings: AppSettings,
        allow_clear_codex_profiles: bool,
    ) -> Result<AppState, ManagementCoreError> {
        if let Some(remote_key) = settings
            .remote_management_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(ToOwned::to_owned)
        {
            match quotio_platform::set_credential(
                quotio_platform::REMOTE_MANAGEMENT_KEY_ACCOUNT,
                &remote_key,
            ) {
                Ok(()) => {
                    settings.remote_management_key = None;
                    self.credential_error = None;
                }
                Err(error) => {
                    self.credential_error =
                        Some(format!("远程管理密钥无法写入安全存储：{}", error));
                    settings.remote_management_key = Some(remote_key);
                }
            }
        }

        let mut persisted = settings.clone();
        persisted.remote_management_key = None;
        // 只有前端明确声明“这是用户删除最后一条方案”的保存，才允许把磁盘里
        // 已存在的 codex_profiles 清成空数组。其它设置保存只更新属性，不让
        // stale/默认化的空列表覆盖已有方案。
        let allow_profile_clear = allow_clear_codex_profiles
            && !self.settings.codex_profiles.is_empty()
            && persisted.codex_profiles.is_empty();
        settings = write_settings_with_profile_clear(&persisted, allow_profile_clear).map_err(
            |error| ManagementCoreError::Unavailable(format!("无法保存应用设置：{}", error)),
        )?;

        // 「顺序故障转移」要靠 config.yaml 的 fill-first 路由 + 关闭冷却才生效,这两者都没有
        // 热更新接口(管理 API 只有路由,且我们统一走重启)。所以**只在进/出失败转移这条边界**
        // 上重启代理来一次性应用。手动开关 disable_cooling 不在此触发(沿用旧行为:写配置、下次
        // 启动生效,不打断在跑的请求);前端 selectMode 也按同一条边界跳过热推路由,二者必须一致,
        // 否则会出现「前端以为后端会重启而跳过推路由、后端却不重启 → 路由永不生效」。
        let failover_changed = (self.settings.scheduler_rule == "priority_failover")
            != (settings.scheduler_rule == "priority_failover");
        // 「禁用图像生成」同样必须重启才生效,而且是被两件事叠着坑的:
        //   ① CLIProxyAPI 对该字段的热加载**只打日志**(internal/api/server.go 的 reload 分支
        //      仅 `log.Infof("disable-image-generation updated: ...")`),不像隔壁 disable-cooling
        //      会真的调 `auth.SetQuotaCooldownDisabled()` 去应用;
        //   ② 它还会用自己内存里的**旧值回写 config.yaml**,把我们刚写进去的覆盖掉
        //      (写回的是字符串形式,所以会看到 `'true'` 带引号——Quotio 自己从不加引号)。
        // 结果就是用户改完开关**看不到任何变化**(实测:生图端点一直 404、或一直往 codex 请求
        // 注入图像工具)。重启走 `proxy.start()`,它会用当前设置重新生成 config.yaml,代理再从头
        // 以新模式启动,两个坑一起绕过。
        let image_gen_changed =
            self.settings.disable_image_generation != settings.disable_image_generation;
        self.settings = settings;
        if self.settings.remote_management_key.is_none() {
            self.settings.remote_management_key = None;
        }
        self.proxy.sync_settings(&self.settings);
        if let Err(err) = self.proxy.write_config(&self.settings) {
            eprintln!("[save_settings] write_config failed: {err}");
        }
        if failover_changed || image_gen_changed {
            // 重启前先刷新一次运行状态:刚启动 / 上一会话收养的代理,缓存的 status 可能还是旧值,
            // 不刷新会漏判而跳过重启 → 失败转移仍带着旧路由 / 冷却跑。
            self.proxy.refresh(&self.settings);
            if matches!(self.proxy.state.status, ProxyStatusKind::Running) {
                if let Err(err) = self.restart_proxy() {
                    eprintln!("[save_settings] restart after settings change failed: {err}");
                }
            }
        }
        Ok(self.app_state())
    }

    pub fn start_proxy(&mut self) -> Result<AppState, ProxyCoreError> {
        if let Err(error) = self.proxy.start(&self.settings) {
            if matches!(self.proxy.state.status, ProxyStatusKind::Starting) {
                let detail = error.to_string();
                self.proxy.state.status = ProxyStatusKind::Error;
                self.proxy.state.health = ProxyHealthState::unhealthy(now_unix_seconds(), &detail);
                self.proxy.state.message = detail;
            }
            return Err(error);
        }
        Ok(self.app_state())
    }

    fn ensure_proxy_running(&mut self) -> Result<(), ManagementCoreError> {
        let proxy = self.app_state().proxy;
        if !proxy_needs_start(&proxy.status) {
            return validate_proxy_running(&proxy);
        }

        match self.start_proxy() {
            Ok(state) => validate_proxy_running(&state.proxy),
            Err(_) => validate_proxy_running(&self.proxy.state),
        }
    }

    pub fn stop_proxy(&mut self) -> Result<AppState, ProxyCoreError> {
        self.proxy.stop(&self.settings)?;
        Ok(self.app_state())
    }

    /// Release the proxy on app exit: stop a Quotio-started child + fallback
    /// bridge, and terminate an adopted/external proxy by its port, so closing
    /// the app doesn't leave the proxy API running in the background.
    pub fn shutdown(&mut self) {
        with_agent_config_io_lock(|| self.shutdown_unlocked());
    }

    fn shutdown_unlocked(&mut self) {
        // 「退出时保留代理」:整套代理栈 + 账号绑定 / 调度状态原样保留,只关 UI 窗口,让正在
        // 连着本地代理的 Codex 等客户端不会因断连被拖崩。下次启动 Quotio 会探测并接管仍在
        // 运行的那个代理(refresh 里的 adopt 逻辑)。
        if self.settings.keep_proxy_on_exit {
            return;
        }
        if let Err(error) = self.finish_codex_session_unlocked(true) {
            eprintln!("[shutdown] cleanup Codex session failed: {error}");
        }
        let _ = scheduler::release_all_in(&quotio_platform::proxy_auth_dir());
        self.proxy.shutdown(&self.settings);
    }

    pub fn restart_proxy(&mut self) -> Result<AppState, ProxyCoreError> {
        self.proxy.stop(&self.settings)?;
        thread::sleep(Duration::from_millis(250));
        self.proxy.start(&self.settings)?;
        Ok(self.app_state())
    }

    pub fn rewrite_proxy_config(&self) {
        if let Err(err) = self.proxy.write_config(&self.settings) {
            eprintln!("[rewrite_proxy_config] write_config failed: {err}");
        }
    }

    /// 新增/删除 Kiro 账号后热同步(不重启代理核心):
    /// ① 重刷 kiro-rs sidecar 凭据(kiro-rs 自热加载,首个 Kiro 号时顺带拉起 sidecar);
    /// ② 重写 CLIProxyAPI 配置(fsnotify 热加载,首个 Kiro 号时注册 kiro provider 块)。
    /// 供 Kiro 设备流登录成功后调用,让新号立刻可路由。
    pub fn reconcile_kiro_accounts(&mut self) -> AppState {
        self.proxy.sync_kiro_sidecar();
        self.rewrite_proxy_config();
        self.app_state()
    }

    pub fn proxy_managed_binary_path(&self) -> PathBuf {
        self.proxy.managed_binary_path()
    }

    /// Path where the managed cloudflared binary lives (next to the proxy core).
    pub fn cloudflared_binary_path(&self) -> PathBuf {
        let binary_name = if cfg!(target_os = "windows") {
            "cloudflared.exe"
        } else {
            "cloudflared"
        };
        self.proxy_managed_binary_path()
            .parent()
            .map(|dir| dir.join(binary_name))
            .unwrap_or_else(|| PathBuf::from(binary_name))
    }

    /// The local port the proxy listens on (used by the tunnel target URL).
    pub fn proxy_port(&self) -> u16 {
        self.settings.proxy_port
    }

    pub fn finalize_proxy_download(&mut self, tag: String) -> AppState {
        self.proxy.finalize_download(tag, &self.settings);
        self.app_state()
    }

    pub fn check_proxy_health(&mut self) -> AppState {
        self.proxy.check_health(&self.settings);
        self.app_state()
    }

    /// 清空所有请求记录(usage_store / SQLite)。日志页「请求」tab 的删除按钮调用。
    /// 注意:与仪表盘历史用量同源,清空会一并抹掉仪表盘的历史数据。
    pub fn clear_request_logs(&mut self) -> AppState {
        self.usage_store.clear();
        self.app_state()
    }

    /// 请求记录总数。日志页删除前的二次确认用它告知用户实际会删多少条。
    pub fn count_request_logs(&self) -> usize {
        self.usage_store.count()
    }

    pub fn management_client(&mut self) -> Result<ManagementApiClient, ManagementCoreError> {
        self.proxy.refresh(&self.settings);

        if matches!(self.settings.connection_mode, ConnectionMode::Local)
            && !matches!(self.proxy.state.status, ProxyStatusKind::Running)
        {
            return Err(ManagementCoreError::Unavailable(
                "代理核心未运行，无法访问本地管理接口。".to_string(),
            ));
        }

        let management_endpoint = match self.settings.connection_mode {
            ConnectionMode::Local => self.proxy.state.management_endpoint.clone(),
            ConnectionMode::Remote => {
                if self
                    .settings
                    .remote_endpoint_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|endpoint| !endpoint.is_empty())
                    .is_none()
                {
                    return Err(ManagementCoreError::Unavailable(
                        "远程管理接口地址未配置。".to_string(),
                    ));
                }
                self.settings.management_endpoint()
            }
        };

        let management_key = match self.settings.connection_mode {
            ConnectionMode::Local => self.proxy.management_key.clone(),
            ConnectionMode::Remote => self
                .settings
                .remote_management_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(ToOwned::to_owned)
                .or_else(secure_remote_management_key)
                .ok_or_else(|| {
                    ManagementCoreError::Unavailable("远程管理接口密钥未配置。".to_string())
                })?,
        };

        Ok(ManagementApiClient::local(
            management_endpoint,
            management_key,
        ))
    }

    pub async fn refresh_management_snapshot(&mut self) -> Result<AppState, ManagementCoreError> {
        let client = self.management_client()?;
        // Enable per-request telemetry so the usage queue fills (idempotent).
        // Draining the queue is owned by the background collector — the single
        // consumer that persists events to the usage store — so this snapshot
        // refresh no longer competes for the destructive `/usage-queue` read.
        let _ = client.set_usage_statistics_enabled(true).await;
        let snapshot = client.refresh_snapshot().await?;
        Ok(self.apply_management_snapshot(snapshot))
    }

    /// Shared handle to the persistent usage store, for the background collector
    /// that drains the proxy's (destructive) usage queue and persists events.
    pub fn usage_store(&self) -> Arc<UsageStore> {
        self.usage_store.clone()
    }

    /// Aggregated KPI totals for the dashboard, over a filtered time range.
    pub fn query_usage_stats(&self, query: &UsageQuery) -> UsageAggregate {
        self.usage_store.query_stats(query)
    }

    /// Per-account rollup for the dashboard summary table.
    pub fn query_account_summary(&self, query: &UsageQuery) -> Vec<AccountSummaryRow> {
        self.usage_store.account_summary(query)
    }

    /// Time-bucketed rollup for the dashboard usage charts.
    pub fn query_usage_timeseries(
        &self,
        query: &UsageQuery,
        bucket: UsageChartBucket,
    ) -> Vec<UsageTimeSeriesPoint> {
        self.usage_store.usage_timeseries(query, bucket)
    }

    /// Per-model rollup for the dashboard model ranking chart.
    pub fn query_usage_model_breakdown(
        &self,
        query: &UsageQuery,
        limit: usize,
    ) -> Vec<UsageModelBreakdownRow> {
        self.usage_store.model_breakdown(query, limit)
    }

    /// Distinct filter values for the dashboard dropdowns.
    pub fn usage_filter_options(&self) -> UsageFilterOptions {
        self.usage_store.filter_options()
    }

    /// Per-account auth health (genuine 401/403 vs rate-limit/server errors),
    /// so the accounts panel only suggests re-auth on real auth failures.
    pub fn account_auth_health(&self) -> Vec<AccountAuthHealth> {
        self.usage_store.account_auth_health(20)
    }

    /// Configured model prices for cost estimation.
    pub fn model_prices(&self) -> Vec<ModelPrice> {
        self.usage_store.model_prices()
    }

    /// Replace the configured model prices.
    pub fn set_model_prices(&self, prices: &[ModelPrice]) {
        self.usage_store.set_model_prices(prices);
    }

    pub fn apply_management_snapshot(&mut self, snapshot: ManagementSnapshot) -> AppState {
        self.management_snapshot = snapshot;
        self.app_state()
    }

    /// Fetch real provider quotas (Codex/OpenAI today) and cache them.
    /// Network I/O is blocking, so callers should invoke this off the hot path
    /// (e.g. the Quota page refresh action), not on every `app_state()`.
    pub fn refresh_quotas(&mut self) -> AppState {
        self.quotas = quota::fetch_all_quotas(self.proxy_upstream_url().as_deref());
        self.app_state()
    }

    /// The upstream proxy URL the user configured in Settings, if non-empty.
    /// Quota fetching routes provider requests through it (mirroring the macOS
    /// reference app), falling back to OS proxy env vars when it is empty.
    pub fn proxy_upstream_url(&self) -> Option<String> {
        let trimmed = self.settings.proxy_url.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// Store quotas fetched off-thread, so the Tauri command can run the
    /// (blocking) network fetch without holding the lock or blocking the UI.
    pub fn set_quotas(&mut self, quotas: Vec<AccountQuota>) -> AppState {
        self.store_quotas(quotas);
        self.app_state()
    }

    /// 只存配额不生成快照（调用方随后自己跑 [`Self::scheduler_reconcile`] + `app_state`）。
    pub fn store_quotas(&mut self, quotas: Vec<AccountQuota>) {
        // Preserve last-known-good quota. A probe routed through a flaky upstream
        // proxy often comes back blank (no models, not forbidden, not auth-failed)
        // for some accounts; blindly storing that flaps each card to "额度获取失败"
        // and back every poll. So when SOME accounts succeeded, keep the previous
        // numbers for the ones that came back transiently blank. If EVERY account
        // is blank, store as-is — that's a real "proxy unreachable" the UI surfaces
        // (rather than masking an outage behind stale numbers).
        fn is_blank(account: &AccountQuota) -> bool {
            account.models.is_empty()
                && !account.is_forbidden
                && account.status_message.as_deref() != Some("auth_failed")
        }
        if quotas.iter().all(is_blank) {
            self.quotas = quotas;
            return;
        }
        let previous = std::mem::take(&mut self.quotas);
        self.quotas = quotas
            .into_iter()
            .map(|account| {
                if is_blank(&account) {
                    if let Some(old) = previous.iter().find(|old| {
                        old.provider_id == account.provider_id
                            && old.account_key == account.account_key
                    }) {
                        if !old.models.is_empty() {
                            return old.clone();
                        }
                    }
                }
                account
            })
            .collect();
    }

    /// 智能调度评估 + 守门执行。每次配额刷新后调用；规则关闭时负责把
    /// standby 账号放回池子（fail-open 同理）。返回是否改动了池子状态。
    pub fn scheduler_reconcile(&mut self) -> bool {
        let dir = quotio_platform::proxy_auth_dir();
        // 健康隔离(隔离 403/鉴权失败、健康恢复后放回)在两种调度模式下都跑。
        let health_changed = scheduler::reconcile_health_isolation_in(&dir, &self.quotas);

        // 顺序故障转移:不做单号独占,健康号全启用 + 把手动顺序写成代理认的
        // attributes.priority,由代理 fill-first 按序用号、坏了无感顺位(不报错给客户端)。
        if self.settings.scheduler_rule == "priority_failover" {
            let providers = scheduler::discover_schedulable_providers(&dir);
            let now_unix = now_unix_seconds() as i64;
            let mut any_changed = health_changed;
            self.schedulers.retain(|pid, _| providers.contains(pid));
            for provider_id in &providers {
                let pool = scheduler::read_pool_for_provider(&dir, provider_id);
                let candidates =
                    scheduler::build_candidates(&pool, &self.quotas, now_unix, provider_id);
                let (changed, order, active) =
                    scheduler::apply_failover_in(&dir, provider_id, &pool, &candidates);
                let target_label = active
                    .as_ref()
                    .and_then(|file| candidates.iter().find(|c| &c.file_name == file))
                    .map(|c| c.label.clone());
                let state = self
                    .schedulers
                    .entry(provider_id.clone())
                    .or_insert_with(|| ProviderSchedulerState {
                        current: None,
                        target_label: None,
                        current_reset_at: None,
                        standby_count: 0,
                        failure_recheck_at: None,
                        consecutive_target_failures: 0,
                        exhausted: Default::default(),
                        order: Vec::new(),
                    });
                state.current = active.map(|file| (file, Instant::now()));
                state.target_label = target_label;
                state.standby_count = 0;
                state.order = order;
                any_changed |= changed;
            }
            return any_changed;
        }

        // 不在顺序故障转移模式:清掉之前写给代理的 attributes.priority,避免残留让 fill-first
        // 仍按旧手动顺序路由(只清这个代理键,不动用户手动顺序 quotio_priority)。
        let priority_cleared = scheduler::clear_proxy_priorities_in(&dir);

        if self.settings.scheduler_rule != "reset_soonest" {
            let changed = scheduler::release_all_in(&dir);
            self.schedulers.clear();
            return health_changed || changed || priority_cleared;
        }

        let providers = scheduler::discover_schedulable_providers(&dir);
        let now_unix = now_unix_seconds() as i64;
        let min_hold = Duration::from_secs(self.settings.scheduler_min_hold_minutes as u64 * 60);
        let margin = self.settings.scheduler_switch_margin_minutes as i64 * 60;
        let mut any_changed = health_changed || priority_cleared;

        // 清理已不存在的服务商。
        self.schedulers.retain(|pid, _| providers.contains(pid));

        for provider_id in &providers {
            let pool = scheduler::read_pool_for_provider(&dir, provider_id);
            let mut candidates =
                scheduler::build_candidates(&pool, &self.quotas, now_unix, provider_id);

            let state = self
                .schedulers
                .entry(provider_id.clone())
                .or_insert_with(|| ProviderSchedulerState {
                    current: None,
                    target_label: None,
                    current_reset_at: None,
                    standby_count: 0,
                    failure_recheck_at: None,
                    consecutive_target_failures: 0,
                    exhausted: Default::default(),
                    order: Vec::new(),
                });

            // 额度耗尽迟滞:把余量 ≤3% 的号踢出可选(状态记在 state.exhausted,余量
            // 回 >5% 才放回),让 pick_target 改选满血待命号,而不是死磕快耗尽的号。
            scheduler::apply_exhaustion_hysteresis(&mut candidates, &mut state.exhausted);

            let current = state
                .current
                .as_ref()
                .map(|(file, since)| (file.as_str(), since.elapsed()));

            let Some(target) = scheduler::pick_target(&candidates, current, min_hold, margin)
            else {
                let changed = scheduler::release_provider_in(&dir, provider_id);
                state.current = None;
                state.target_label = None;
                state.current_reset_at = None;
                state.standby_count = 0;
                // 无可用目标也展示顺序(全部变暗、无激活号)。
                state.order = scheduler::build_order(&pool, &candidates, None);
                any_changed |= changed;
                continue;
            };

            let target_changed = state
                .current
                .as_ref()
                .map(|(file, _)| file != &target)
                .unwrap_or(true);
            if target_changed {
                state.current = Some((target.clone(), Instant::now()));
                // 换了目标号:旧号的失败连击清零,新号从头计。
                state.consecutive_target_failures = 0;
            }
            let (pool_changed, standby_count) = scheduler::apply_target_in(&dir, &pool, &target);

            let picked = candidates.iter().find(|c| c.file_name == target);
            state.target_label = picked.map(|c| c.label.clone());
            state.current_reset_at = picked.and_then(|c| c.session_reset_at);
            state.standby_count = standby_count;
            state.order = scheduler::build_order(&pool, &candidates, Some(&target));
            any_changed |= target_changed || pool_changed;
        }
        any_changed
    }

    /// 用量事件里出现**当前目标账号**的失败请求 → 返回 true 表示该立刻重拉配额重选。
    ///
    /// 混合策略:鉴权失败(401/403)token 不会自愈 → **第 1 次就切**,且不受 60s 冷却限制;
    /// 其它失败(5xx / 网络抖动)可能只是上游瞬时抖动 → **连续累计到阈值才切**,并带 60s
    /// 冷却,防上游全局抖动时反复空切。目标号出现一次成功即把非鉴权连击清零。
    /// (真正切不切由随后的重探测 + reconcile 自校验决定,这里只负责「该不该重评估」。)
    pub fn scheduler_should_recheck_for_failures(
        &mut self,
        events: &[quotio_types::UsageEvent],
    ) -> bool {
        if self.settings.scheduler_rule != "reset_soonest" {
            return false;
        }
        /// 非鉴权失败连续多少次才触发重选(鉴权 401/403 不走计数,直接切)。
        const NON_AUTH_SWITCH_AFTER: u32 = 3;
        let mut should_recheck = false;
        for state in self.schedulers.values_mut() {
            let Some(label) = state.target_label.clone() else {
                state.consecutive_target_failures = 0;
                continue;
            };
            // 只看当前目标号的事件,按时间顺序:成功清零、非鉴权失败累加、鉴权失败立即切。
            let mut target_events: Vec<&quotio_types::UsageEvent> = events
                .iter()
                .filter(|event| event.source.as_deref() == Some(label.as_str()))
                .collect();
            target_events.sort_by_key(|event| event.timestamp_ms);

            let mut auth_failure = false;
            for event in target_events {
                if !event.failed {
                    state.consecutive_target_failures = 0;
                } else if matches!(event.status_code, Some(401) | Some(403)) {
                    auth_failure = true;
                    break;
                } else {
                    state.consecutive_target_failures =
                        state.consecutive_target_failures.saturating_add(1);
                }
            }

            let cooled = state
                .failure_recheck_at
                .map(|last| last.elapsed() >= Duration::from_secs(60))
                .unwrap_or(true);

            if auth_failure {
                // 鉴权失败:绕过冷却,立即重选。
                state.failure_recheck_at = Some(Instant::now());
                state.consecutive_target_failures = 0;
                should_recheck = true;
            } else if state.consecutive_target_failures >= NON_AUTH_SWITCH_AFTER && cooled {
                state.failure_recheck_at = Some(Instant::now());
                state.consecutive_target_failures = 0;
                should_recheck = true;
            }
        }
        should_recheck
    }

    /// 任一服务商的选中账号额度是否已刷新（后台线程用：到点提前触发重评估）。
    pub fn scheduler_reset_due(&self) -> bool {
        if self.settings.scheduler_rule != "reset_soonest" {
            return false;
        }
        let now = now_unix_seconds() as i64;
        self.schedulers.values().any(|state| {
            state.current.is_some()
                && state
                    .current_reset_at
                    .map(|reset| reset <= now)
                    .unwrap_or(false)
        })
    }

    /// 智能调度开启时,各服务商当前选中的目标账号文件 `(provider_id, file_name)`。
    /// 后台主动健康探测用:只探这些目标号(不全量),过期/被禁就提前触发重选,
    /// 把「闲置一段时间后首个请求」的报错也省掉。
    pub fn scheduler_active_target_files(&self) -> Vec<(String, String)> {
        if self.settings.scheduler_rule != "reset_soonest" {
            return Vec::new();
        }
        self.schedulers
            .iter()
            .filter_map(|(provider_id, state)| {
                state
                    .current
                    .as_ref()
                    .map(|(file, _)| (provider_id.clone(), file.clone()))
            })
            .collect()
    }

    /// 调度状态快照（给前端展示）。
    fn scheduler_status(&self) -> quotio_types::SchedulerStatus {
        let entries: Vec<quotio_types::ProviderSchedulerEntry> = self
            .schedulers
            .iter()
            .map(|(pid, state)| quotio_types::ProviderSchedulerEntry {
                provider_id: pid.clone(),
                target_label: state.target_label.clone(),
                target_reset_at_unix: state.current_reset_at,
                standby_count: state.standby_count,
                order: state.order.clone(),
            })
            .collect();
        let first = entries.first();
        quotio_types::SchedulerStatus {
            rule: self.settings.scheduler_rule.clone(),
            target_label: first.and_then(|e| e.target_label.clone()),
            target_reset_at_unix: first.and_then(|e| e.target_reset_at_unix),
            standby_count: entries.iter().map(|e| e.standby_count).sum(),
            providers: entries,
        }
    }

    /// Import a CLIProxyAPI account JSON file into the auth directory
    /// (`~/.cli-proxy-api`) so its account shows up in quota and is usable by
    /// the proxy. The filename is sanitized to a basename.
    pub fn import_auth_file(&mut self, filename: &str, content: &str) -> Result<AppState, String> {
        let base = std::path::Path::new(filename)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "无效的文件名".to_string())?;
        if !base.to_ascii_lowercase().ends_with(".json") {
            return Err("仅支持 .json 账号文件".to_string());
        }
        let parsed: serde_json::Value =
            serde_json::from_str(content).map_err(|_| "文件内容不是有效的 JSON".to_string())?;
        let dir = quotio_platform::proxy_auth_dir();
        std::fs::create_dir_all(&dir).map_err(|error| format!("创建 auth 目录失败：{}", error))?;

        // sub2api-data export: tokens are nested under each account's
        // `credentials`, so expand accounts[] and flatten/convert each to a
        // CLIProxyAPI auth object before writing (openai → codex).
        if let Some(items) = convert_sub2api_accounts(&parsed) {
            for item in &items {
                Self::write_single_auth_import(&dir, item, base)?;
            }
        // accounts-export.json: { accounts: [{ token, refreshToken, email, accountId, … }] }
        // —— 扁平驼峰、无 id_token,转换成 codex auth 后逐个落地。
        } else if let Some(items) = convert_accounts_export(&parsed) {
            for item in &items {
                Self::write_single_auth_import(&dir, item, base)?;
            }
        // If the file is a JSON array (e.g. cpa-manager batch export), unpack
        // each element into its own auth file with a proper provider-email name.
        } else if let Some(arr) = parsed.as_array() {
            if arr.is_empty() {
                return Err("导入文件为空数组".to_string());
            }
            if !arr.iter().any(serde_json::Value::is_object) {
                return Err("导入文件中没有账号对象".to_string());
            }
            for item in arr {
                if !item.is_object() {
                    continue;
                }
                Self::write_single_auth_import(&dir, item, base)?;
            }
        } else if parsed.is_object() {
            Self::write_single_auth_import(&dir, &parsed, base)?;
        } else {
            return Err("JSON 内容必须是对象或数组".to_string());
        }

        dedup_codex_auth_keep_newest(&dir, &self.settings.codex_bound_account);
        Ok(self.app_state())
    }

    fn write_single_auth_import(
        dir: &std::path::Path,
        item: &serde_json::Value,
        original_filename: &str,
    ) -> Result<(), String> {
        let obj = item.as_object().ok_or("无效的账号对象")?;

        // Determine provider type from the object or filename.
        let provider = obj
            .get("type")
            .or_else(|| obj.get("provider"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                // Guess from the "id" field: "kiro_xxx" → "kiro", "codex_xxx" → "codex"
                obj.get("id")
                    .and_then(|v| v.as_str())
                    .and_then(|id| id.split('_').next())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| {
                // Last resort: filename prefix before first _ or -
                let stem = original_filename
                    .trim_end_matches(".json")
                    .trim_end_matches(".JSON");
                stem.split(|c: char| c == '_' || c == '-')
                    .next()
                    .unwrap_or(stem)
                    .to_string()
            });

        // Build a clean auth object with `type` always set.
        let mut output = item.clone();
        if let Some(out_obj) = output.as_object_mut() {
            out_obj
                .entry("type".to_string())
                .or_insert_with(|| serde_json::Value::String(provider.clone()));
        }

        // 文件名 = <provider>-<唯一标识>.json。标识见 auth_file_ident:多份「没 email」的账号
        // 不再都落到 <provider>-unknown.json 互相覆盖(= 多选导入只进来一个的根因)。
        if provider.contains(['/', '\\', ':']) {
            return Err("账号提供方名称无效".to_string());
        }
        let target_name = format!("{}-{}.json", provider, auth_file_ident(item));
        let target = dir.join(&target_name);

        let json = serde_json::to_vec_pretty(&output).map_err(|_| "序列化账号失败")?;
        quotio_platform::atomic_write(&target, &json, true)
            .map_err(|error| format!("写入账号文件失败：{error}"))
    }

    /// De-duplicate codex auth files by account identity (keep bound / newest),
    /// so re-importing or re-logging-in the same account never leaves two files
    /// (= two cards, two pool entries). Best-effort; safe to call repeatedly.
    pub fn dedup_codex_auth(&self) {
        dedup_codex_auth_keep_newest(
            &quotio_platform::proxy_auth_dir(),
            &self.settings.codex_bound_account,
        );
    }

    pub fn update_fallback_configuration(
        &mut self,
        action: FallbackConfigAction,
    ) -> Result<AppState, ManagementCoreError> {
        self.fallback = apply_fallback_action(self.fallback.clone(), action)?;
        self.fallback_runtime.route_states = derive_fallback_route_states(&self.fallback);
        if !self.fallback.is_route_caching_enabled || !self.fallback.is_enabled {
            self.fallback_runtime.route_states.clear();
        }
        write_fallback_configuration(&self.fallback).map_err(|error| {
            ManagementCoreError::Unavailable(format!("无法保存 fallback 配置：{}", error))
        })?;
        Ok(self.app_state())
    }

    pub fn detect_agents(&mut self) -> AppState {
        // 用户主动重新检测时跳过上次未找到应用的短期缓存。
        let _ = self.resolve_codex_app_path(codex_launch::detect_codex_app_path);
        self.app_state()
    }

    pub fn read_agent_configuration(
        &self,
        agent_id: &str,
    ) -> Result<SavedAgentConfiguration, ManagementCoreError> {
        agent_config::read_agent_configuration(agent_id)
    }

    pub fn configure_agent(
        &mut self,
        request: AgentConfigurationRequest,
    ) -> Result<AppState, ManagementCoreError> {
        agent_config::configure_agent(request)?;
        Ok(self.app_state())
    }

    pub fn configure_agent_with_result(
        &mut self,
        request: AgentConfigurationRequest,
    ) -> Result<AgentConfigurationResult, ManagementCoreError> {
        agent_config::configure_agent(request)
    }

    /// 一键启动 Codex：写入临时代理配置，按方案保留现有登录或注入绑定账号。
    /// 参数全部来自已保存的设置（codex_* 字段）。
    pub fn codex_start(&mut self, profile_id: &str) -> Result<String, ManagementCoreError> {
        self.codex_start_with_login(profile_id, false)
    }

    /// 单次试启动不修改已保存的方案。切换时先还原上一次启动前的登录。
    pub fn codex_start_with_login(
        &mut self,
        profile_id: &str,
        keep_login_once: bool,
    ) -> Result<String, ManagementCoreError> {
        with_agent_config_io_lock(|| self.codex_start_unlocked(profile_id, keep_login_once))
    }

    /// 解析 Codex 桌面应用路径:优先用设置里手填 / 上次探测到的那条,失效了再重新探测。
    ///
    /// 关键是**探测结果要写回设置**。商店版 Codex 会自动更新,版本号在安装目录里
    /// (`...\WindowsApps\OpenAI.Codex_<版本>_x64__<hash>\app\Codex.exe`),更新后旧目录直接被
    /// 删掉,设置里存的那条就永久失效了。之前这里只是静默回退到探测结果、不回写,于是「智能体」
    /// 页一直显示那条已经不存在的旧路径,用户点「探测」也看不出任何变化,只能以为是自己配错了。
    fn resolve_codex_app_path(
        &mut self,
        detect: impl FnOnce() -> Option<PathBuf>,
    ) -> Result<PathBuf, ManagementCoreError> {
        let configured = self.settings.codex_app_path.trim().to_string();
        if !configured.is_empty() && Path::new(&configured).is_file() {
            return Ok(PathBuf::from(configured));
        }
        let detected = detect().ok_or_else(|| {
            ManagementCoreError::Unavailable(
                "未找到 Codex 桌面应用，请确认已安装并在启动方案中点击「探测」重试".to_string(),
            )
        })?;
        let detected_text = detected.to_string_lossy().to_string();
        if detected_text != configured {
            self.settings.codex_app_path = detected_text;
            // best-effort:写盘失败不该拦下启动,顶多是下次再探一遍。
            match write_settings(&self.settings) {
                Ok(written) => self.settings = written,
                Err(error) => eprintln!("[codex_start] 回写探测到的 Codex 路径失败: {error}"),
            }
        }
        Ok(detected)
    }

    fn codex_start_unlocked(
        &mut self,
        profile_id: &str,
        keep_login_once: bool,
    ) -> Result<String, ManagementCoreError> {
        let profile_id = profile_id.trim();

        // 先确认目标方案仍存在；无效/过期 id 不能打断当前正在运行的有效会话。
        let profile = self
            .settings
            .codex_profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .cloned()
            .ok_or_else(|| {
                ManagementCoreError::Unavailable("找不到该启动方案，请刷新后重试".to_string())
            })?;

        // 在停止已有会话前先校验目标方案，避免输入错误导致现有会话中断。
        let (proxy_url, api_key) = self
            .codex_model_fetch_params(&profile.proxy_url, &profile.api_key)
            .map_err(|_| ManagementCoreError::Unavailable("请检查启动方案的代理地址".into()))?;
        if profile.model.trim().chars().any(char::is_control) {
            return Err(ManagementCoreError::Unavailable(
                "模型名称不能包含控制字符".into(),
            ));
        }

        let account_key = codex_launch_account(&profile, keep_login_once)?;
        let check_model = |local: &str, endpoint: &str, key: &str| {
            codex_launch::check_local_model(local, endpoint, key, &profile.model)
                .map_err(ManagementCoreError::Unavailable)
        };
        // 已经在跑：同一套幂等返回；切换时先检查目标，避免选错模型中断现有会话。
        let active = self.codex_active();
        if active
            && self.codex_active_account_key.as_deref() == account_key
            && codex_runtime_satisfies_start(
                self.codex_session.as_ref(),
                self.codex_cleanup_pending,
                self.codex_active_profile_id.as_deref(),
                profile_id,
            )
        {
            // A kept/recovered Codex session can outlive its local proxy. Repair only the
            // proxy here: tearing the session down would rewrite its backup and markers.
            self.ensure_proxy_running()?;
            return Ok("该方案已在运行".to_string());
        }
        // 探测失败时保留当前 Codex 实例和配置。CLI 方案不依赖桌面应用。
        let mode = if profile.launch_mode.trim().is_empty() {
            "app".to_string()
        } else {
            profile.launch_mode.trim().to_string()
        };
        let app_exe = if mode == "cli" {
            None
        } else {
            Some(self.resolve_codex_app_path(codex_launch::detect_codex_app_path)?)
        };
        if active {
            self.ensure_proxy_running()?;
            check_model(&self.proxy.state.endpoint, &proxy_url, &api_key)?;
            self.codex_stop_unlocked()?;
        }

        // 即使备份已经不存在，上一次启动也可能在“写 marker 成功、写备份失败”之间中断。
        // 新事务开始前先全量释放明确属于 Quotio 的残留 marker；失败时不冒险继续启动。
        let released = match codex_launch::reconcile_login_only_markers_unlocked(None) {
            Ok(released) => released,
            Err(error) => {
                self.codex_active_profile_id = Some(profile_id.to_string());
                self.codex_active_account_key = account_key.map(str::to_owned);
                self.codex_cleanup_pending = true;
                return Err(ManagementCoreError::Unavailable(error));
            }
        };
        if released > 0 {
            let _ = self.scheduler_reconcile();
        }

        // 从 mark 之后到会话建立之间任何一步 `?` 失败,都必须回滚 login-only 占用,
        // 否则绑定账号会卡在 disabled、被踢出代理池,而用户只看到「启动失败」。
        // 用闭包收口所有早退,在下方 Err 分支统一回滚(放回账号 + 还原可能写出的备份)。
        let launch_outcome = (|| -> Result<String, ManagementCoreError> {
            // 绑定的启动账号默认走 login-only：写 disabled 排除出代理池，避免它被轮换。
            // 开启「吸收」时跳过，让该账号继续参与代理轮换。
            if let Some(key) = account_key.filter(|_| !self.settings.absorb_bound_account) {
                codex_launch::mark_bound_account_login_only_unlocked(key)
                    .map_err(ManagementCoreError::Unavailable)?;
                let _ = self.scheduler_reconcile();
            }

            self.ensure_proxy_running()?;
            // Binding a login-only account can change the available pool.
            // Fail inside the rollback guard, before closing Codex or writing config.
            check_model(&self.proxy.state.endpoint, &proxy_url, &api_key)?;
            // 只有 Codex 真在跑时才关它（避免运行中的实例覆盖我们写的 config、并让它重启读到新
            // 配置）并等它退干净；没在跑（典型：首次启动 / 切换时已先停掉旧的）就别白等这 500ms。
            if codex_launch::codex_app_process_running() {
                codex_launch::close_codex_app();
                thread::sleep(Duration::from_millis(500));
            }
            dream_skin::cleanup_if_present().map_err(|error| {
                ManagementCoreError::Unavailable(format!("清理旧 Dream Skin 会话失败：{error}"))
            })?;
            // 仅备份本次接管的文件（停止或异常退出后从这个文件还原）。
            codex_launch::write_launch_backup_for_session_unlocked(
                codex_launch::CodexLaunchSessionState {
                    profile_id: profile_id.to_string(),
                    account_key: account_key.map(str::to_owned),
                    launch_mode: mode.clone(),
                    pid: None,
                    phase: codex_launch::CodexLaunchPhase::Prepared,
                },
            )
            .map_err(ManagementCoreError::Unavailable)?;

            let mut model_slots = std::collections::BTreeMap::new();
            if !profile.model.trim().is_empty() {
                model_slots.insert(ModelSlot::Sonnet, profile.model.trim().to_string());
            }
            let request = AgentConfigurationRequest {
                agent_id: "codex".to_string(),
                mode: AgentConfigMode::Automatic,
                setup_mode: AgentSetupMode::Proxy,
                storage_option: AgentConfigStorageOption::Json,
                proxy_url,
                api_key,
                model_slots,
                use_oauth: false,
                available_models: Vec::new(),
                reasoning_effort: profile.reasoning.clone(),
            };
            // 两种模式共用同一份代理配置。仅绑定账号模式接管 auth.json。
            agent_config::write_codex_proxy_config_no_backup_unlocked(&request)?;
            if let Some(key) = account_key {
                codex_launch::inject_bound_account_unlocked(key)
                    .map_err(ManagementCoreError::Unavailable)?;
            }
            // 刚把 config 切到代理(cliproxyapi)。Codex 只显示 provider 跟当前 config 一致
            // 的历史会话,所以把会话元数据一并对齐到 cliproxyapi,否则历史会话在代理会话里
            // 会消失。此刻 Codex 已关闭(上面 close_codex_app),改库安全。Best-effort。
            let _ = codex_session_visibility::repair_session_visibility_in_default_dir_no_backup_unlocked();

            let use_dream_skin =
                mode == "app" && profile.dream_skin_enabled && cfg!(target_os = "windows");
            let mut skin_fallback = false;
            let pid = if let Some(exe) = app_exe.as_deref() {
                if use_dream_skin {
                    dream_skin::validate_codex_target(exe)
                        .map_err(ManagementCoreError::Unavailable)?;
                    let active_mode = dream_skin::start(
                        &profile.dream_skin_theme_id,
                        profile.dream_skin_mode,
                    )
                    .map_err(|error| {
                        codex_launch::close_codex_app();
                        thread::sleep(Duration::from_millis(400));
                        if let Err(cleanup_error) = dream_skin::cleanup_if_present() {
                            eprintln!(
                                "[codex_start] Dream Skin 启动失败后的清理也失败: {cleanup_error}"
                            );
                        }
                        ManagementCoreError::Unavailable(error)
                    })?;
                    skin_fallback = active_mode != profile.dream_skin_mode;
                    None
                } else {
                    codex_launch::launch_codex_app(exe).map_err(ManagementCoreError::Unavailable)?
                }
            } else {
                codex_launch::launch_codex_cli().map_err(ManagementCoreError::Unavailable)?
            };
            if let Err(error) = codex_launch::mark_launch_session_running_unlocked(pid) {
                if let Some(pid) = pid {
                    codex_launch::kill_process(pid);
                }
                codex_launch::close_codex_app();
                thread::sleep(Duration::from_millis(400));
                return Err(ManagementCoreError::Unavailable(format!(
                    "记录 Codex 启动进程失败：{error}"
                )));
            }

            self.codex_session = Some(codex_launch::CodexSession::new(pid, &mode));
            self.codex_session_generation = self.codex_session_generation.wrapping_add(1);
            self.codex_active_profile_id = Some(profile_id.to_string());
            self.codex_active_account_key = account_key.map(str::to_owned);
            self.codex_cleanup_pending = false;
            Ok(if mode == "cli" {
                "已在终端启动 Codex（停止会还原配置）".to_string()
            } else if skin_fallback {
                "已启动 Codex。完整定制未通过首页布局校验，本次已切换为「官方增强」，保留主题壁纸。".to_string()
            } else if use_dream_skin {
                "已启动 Codex 应用并启用 Dream Skin".to_string()
            } else {
                match pid {
                    Some(pid) => format!("已启动 Codex 应用（pid={pid}）"),
                    None => "已启动 Codex 应用".to_string(),
                }
            })
        })();

        match launch_outcome {
            Ok(message) => Ok(message),
            Err(error) => {
                let cleanup = cleanup_managed_codex_runtime_unlocked()
                    .map_err(ManagementCoreError::Unavailable);
                self.codex_session = None;
                self.codex_active_profile_id = Some(profile_id.to_string());
                self.codex_active_account_key = account_key.map(str::to_owned);
                let cleanup_completed = apply_codex_cleanup_outcome(
                    &cleanup,
                    &mut self.codex_active_profile_id,
                    &mut self.codex_active_account_key,
                    &mut self.codex_cleanup_pending,
                );
                self.codex_session_generation = self.codex_session_generation.wrapping_add(1);
                let _ = self.scheduler_reconcile();

                if cleanup_completed {
                    Err(error)
                } else {
                    let cleanup_error = cleanup.expect_err("failed cleanup must carry an error");
                    Err(ManagementCoreError::Unavailable(format!(
                        "{error}\n启动失败后的 Codex 状态清理也失败：{cleanup_error}"
                    )))
                }
            }
        }
    }

    /// 停止 Codex：杀掉启动的进程 + 还原 auth.json/config.toml 到启动前。
    pub fn codex_stop(&mut self) -> Result<String, ManagementCoreError> {
        with_agent_config_io_lock(|| self.codex_stop_unlocked())
    }

    fn codex_stop_unlocked(&mut self) -> Result<String, ManagementCoreError> {
        let had_session = self.codex_session.is_some();
        let had_backup = codex_launch::launch_backup_exists();
        let had_cleanup_pending = self.codex_cleanup_pending;
        let released = self.finish_codex_session_unlocked(true)?;
        if !had_session && !had_backup {
            return Ok(if released > 0 || had_cleanup_pending {
                "已清理残留的 Codex 登录账号状态".to_string()
            } else {
                "Codex 未在运行".to_string()
            });
        }
        Ok("已停止 Codex 并还原配置".to_string())
    }

    fn finish_codex_session_unlocked(
        &mut self,
        terminate_process: bool,
    ) -> Result<usize, ManagementCoreError> {
        let session = self.codex_session.take();
        let had_backup = codex_launch::launch_backup_exists();
        if terminate_process {
            if let Some(pid) = session.as_ref().and_then(|session| session.pid) {
                codex_launch::kill_process(pid);
            }
            if session.is_some() || had_backup {
                codex_launch::close_codex_app();
                thread::sleep(Duration::from_millis(400));
            }
        }
        let cleanup =
            cleanup_managed_codex_runtime_unlocked().map_err(ManagementCoreError::Unavailable);
        self.codex_session = None;
        apply_codex_cleanup_outcome(
            &cleanup,
            &mut self.codex_active_profile_id,
            &mut self.codex_active_account_key,
            &mut self.codex_cleanup_pending,
        );
        self.codex_session_generation = self.codex_session_generation.wrapping_add(1);
        let _ = self.scheduler_reconcile();
        cleanup
    }

    /// 当前是否有 Codex 一键启动会话在运行。
    pub fn codex_active(&self) -> bool {
        self.codex_session.is_some()
            || self.codex_cleanup_pending
            || codex_launch::launch_backup_exists()
    }

    /// quotio-key-router 插件是否就位(管理目录里已有,或安装包内置了待装载)。
    /// 没有它,「按 key 绑定服务商」就不会生成 `plugins:` 路由配置、绑定形同虚设——
    /// 代理仍按全局轮询命中所有可用池。前端据此给「绑了 key 却不隔离」做防呆警告。
    pub fn key_router_plugin_staged(&self) -> bool {
        let dll_name = if cfg!(windows) {
            "quotio-key-router.dll"
        } else if cfg!(target_os = "macos") {
            "quotio-key-router.dylib"
        } else {
            "quotio-key-router.so"
        };
        // 管理目录的代理插件目录(与 ProxyPaths::new 一致:app_config_dir()/proxy)。
        let managed = quotio_platform::app_config_dir()
            .join("proxy")
            .join("plugins")
            .join(dll_name);
        if managed.is_file() {
            return true;
        }
        // 还没装载,但安装包内置了 → 下次写配置时会自动 stage,也算「有」。
        quotio_platform::proxy_resource_dir()
            .join("plugins")
            .join(dll_name)
            .is_file()
    }

    /// 当前在跑的启动方案 id（没有则 None，前端据此高亮「运行中」那套）。
    pub fn active_codex_profile_id(&self) -> Option<String> {
        self.codex_active_profile_id.clone()
    }

    pub fn codex_keeps_login(&self) -> bool {
        self.codex_session.is_some() && self.codex_active_account_key.is_none()
    }

    /// 监控第一步（持锁，纯内存）：有可监控的会话时返回（会话代数, 探测目标）。
    /// 实际的进程探测（tasklist，几十毫秒）由调用方在锁外执行（[`CodexMonitorProbe::run`]），
    /// 避免拿着 core 锁阻塞 UI 命令。
    pub fn codex_monitor_probe(&self) -> Option<(u64, CodexMonitorProbe)> {
        let session = self.codex_session.as_ref()?;
        let probe = match (session.launch_mode.as_str(), session.pid) {
            // CLI 模式监控终端进程；没拿到终端 pid（cmd start 兜底路径）就无从监控。
            ("cli", Some(pid)) => CodexMonitorProbe::CliByPid(pid),
            ("cli", None) => return None,
            // App 模式按进程名查：启动前已 close_codex_app，跑着的 Codex.exe 都属于本会话。
            _ => CodexMonitorProbe::AppByName,
        };
        Some((self.codex_session_generation, probe))
    }

    /// 监控第二步（持锁，纯内存）：写回锁外的探测结果。用户自己退出 Codex
    /// （没点「停止」）时，自动还原 auth.json/config.toml 并清理会话。
    /// 返回 true 表示发生了自动还原。代数不匹配（探测期间停止/重启过）则丢弃。
    pub fn codex_monitor_apply(&mut self, generation: u64, alive: bool) -> bool {
        with_agent_config_io_lock(|| self.codex_monitor_apply_unlocked(generation, alive))
    }

    fn codex_monitor_apply_unlocked(&mut self, generation: u64, alive: bool) -> bool {
        if generation != self.codex_session_generation {
            return false;
        }
        let Some(session) = self.codex_session.as_mut() else {
            return false;
        };
        if !codex_monitor_observation_requires_cleanup(session, alive) {
            return false;
        }

        let cleanup = self.finish_codex_session_unlocked(false);
        let completed = codex_cleanup_completed(&cleanup);
        if let Err(error) = cleanup {
            eprintln!("[codex_monitor] cleanup Codex session failed: {error}");
        }
        completed
    }

    /// 方案编辑和启动使用同一套参数，返回后释放 core 锁再发 HTTP。
    pub fn codex_model_fetch_params(
        &self,
        endpoint: &str,
        api_key: &str,
    ) -> Result<(String, String), String> {
        codex_launch::proxy_target(&self.proxy.state.endpoint, endpoint, api_key, || {
            self.management_snapshot
                .api_keys
                .first()
                .cloned()
                .or_else(|| get_api_keys().into_iter().next())
                .unwrap_or_default()
        })
    }

    pub fn list_agent_backups(
        &self,
        agent_id: &str,
    ) -> Result<Vec<AgentBackupFile>, ManagementCoreError> {
        agent_config::list_agent_backups(agent_id)
    }

    pub fn restore_agent_backup(
        &mut self,
        agent_id: &str,
        backup_path: &str,
    ) -> Result<AgentConfigurationResult, ManagementCoreError> {
        agent_config::restore_agent_backup(agent_id, backup_path)
    }

    pub fn reset_agent_configuration(
        &mut self,
        agent_id: &str,
    ) -> Result<AgentConfigurationResult, ManagementCoreError> {
        agent_config::reset_agent_configuration(agent_id)
    }

    pub fn credential_status(&self) -> CredentialStatus {
        credential_status(self.credential_error.as_deref())
    }

    pub fn clear_remote_management_key(&mut self) -> Result<AppState, ManagementCoreError> {
        quotio_platform::delete_credential(quotio_platform::REMOTE_MANAGEMENT_KEY_ACCOUNT)
            .map_err(|error| {
                ManagementCoreError::Unavailable(format!("无法删除远程管理密钥：{}", error))
            })?;
        self.settings.remote_management_key = None;
        Ok(self.app_state())
    }

    pub fn discover_available_models(&mut self) -> AppState {
        self.fallback_runtime.available_models =
            models_from_management_snapshot(&self.management_snapshot);
        self.fallback_runtime.model_discovery_status =
            if self.fallback_runtime.available_models.is_empty() {
                self.fallback_runtime.available_models = default_available_models();
                "using_builtin_defaults".to_string()
            } else {
                "from_management_snapshot".to_string()
            };
        self.app_state()
    }

    pub fn refresh_fallback_route_state(&mut self) -> AppState {
        self.fallback_runtime.route_states = derive_fallback_route_states(&self.fallback);
        self.app_state()
    }

    pub fn open_config_root(&self) -> Result<(), ManagementCoreError> {
        quotio_platform::open_file_manager(&quotio_platform::app_config_dir()).map_err(|error| {
            ManagementCoreError::Unavailable(format!("无法打开配置目录：{}", error))
        })
    }

    fn state_snapshot(&self) -> AppState {
        let mut settings = self.settings.clone();
        settings.remote_management_key = None;

        // When the proxy management API reports no auth files (proxy not
        // connected, or stats disabled), backfill from the local auth dir so
        // accounts still appear on the dashboard / providers screens.
        let mut management = self.management_snapshot.clone();
        let local_accounts = list_local_accounts();
        if management.auth_files.is_empty() {
            management.auth_files = local_accounts;
        } else {
            enrich_auth_files_with_local_markers(&mut management.auth_files, &local_accounts);
        }
        let auth_files = management.auth_files.clone();

        AppState {
            migration_phase: MigrationPhase::PlatformAdapters,
            platform: self.platform_info(),
            settings,
            proxy: self.proxy.state.clone(),
            proxy_resources: proxy_resource_status(&self.proxy.paths),
            providers: default_providers(),
            management,
            auth_files,
            quotas: self.quotas.clone(),
            logs: self.usage_store.recent_events(500),
            agents: agents::detect_agents_with_codex_path(&self.settings.codex_app_path),
            api_keys: api_key_entries(&get_api_keys()),
            api_key_bindings: get_api_key_bindings(),
            request_stats: request_stats_from_management(&self.management_snapshot),
            fallback: self.fallback.clone(),
            fallback_runtime: self.fallback_runtime.clone(),
            credentials: self.credential_status(),
            platform_features: quotio_platform::platform_feature_state(
                self.settings.launch_at_login,
                self.settings.notifications_enabled,
            ),
            config_root: quotio_platform::app_config_dir().display().to_string(),
            scheduler: self.scheduler_status(),
        }
    }
}

fn load_or_create_local_api_key() -> String {
    match quotio_platform::get_credential(quotio_platform::LOCAL_API_KEY_ACCOUNT) {
        Ok(Some(key)) if !key.trim().is_empty() => key,
        _ => {
            let key = format!("quotio-local-{}", Uuid::new_v4());
            let _ = quotio_platform::set_credential(quotio_platform::LOCAL_API_KEY_ACCOUNT, &key);
            key
        }
    }
}

fn usage_db_path() -> PathBuf {
    quotio_platform::app_config_dir().join("usage.sqlite")
}

/// Open the on-disk usage store, falling back to an in-memory store (stats won't
/// persist across restarts) if the file can't be opened.
fn open_usage_store() -> Arc<UsageStore> {
    match UsageStore::open(&usage_db_path()) {
        Ok(store) => Arc::new(store),
        Err(_) => Arc::new(UsageStore::open_in_memory()),
    }
}

/// Test-only redirect for [`api_keys_path`]. Management-snapshot tests point this
/// at a seeded temp fixture so assertions read the fixture key instead of the
/// developer's real on-disk `api-keys.json`. Mirrors `PROXY_RESOURCE_ROOT` in
/// quotio-platform, but `#[cfg(test)]`-gated so it is compiled out of release builds.
#[cfg(test)]
static API_KEYS_PATH_OVERRIDE: std::sync::OnceLock<std::sync::RwLock<Option<PathBuf>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn set_api_keys_path_override(path: Option<PathBuf>) {
    let lock = API_KEYS_PATH_OVERRIDE.get_or_init(|| std::sync::RwLock::new(None));
    *lock.write().expect("api-keys path override lock poisoned") = path;
}

fn api_keys_path() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(lock) = API_KEYS_PATH_OVERRIDE.get() {
            if let Some(path) = lock
                .read()
                .expect("api-keys path override lock poisoned")
                .clone()
            {
                return path;
            }
        }
    }
    quotio_platform::app_config_dir().join("api-keys.json")
}

/// The persisted proxy api-keys (client auth keys written into config.yaml).
/// Seeded once with the stable local key; survives restarts until the user
/// edits the list. This is the source of truth, not the regenerated config.yaml.
pub fn get_api_keys() -> Vec<String> {
    match std::fs::read_to_string(api_keys_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
    {
        Some(keys) => keys,
        None => {
            let seed = vec![load_or_create_local_api_key()];
            let _ = save_api_keys(&seed);
            seed
        }
    }
}

fn save_api_keys(keys: &[String]) -> Result<(), String> {
    let path = api_keys_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let body = serde_json::to_string_pretty(keys).map_err(|error| error.to_string())?;
    std::fs::write(&path, body).map_err(|error| error.to_string())?;
    // 明文客户端鉴权密钥的 source of truth:Unix 上收紧到 0600。
    let _ = quotio_platform::set_sensitive_permissions(&path);
    Ok(())
}

pub fn add_api_key(key: String) -> Result<Vec<String>, String> {
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err("API 密钥不能为空。".to_string());
    }
    let mut keys = get_api_keys();
    if !keys.contains(&key) {
        keys.push(key);
        save_api_keys(&keys)?;
    }
    Ok(keys)
}

pub fn remove_api_key(key: &str) -> Result<Vec<String>, String> {
    let mut keys = get_api_keys();
    keys.retain(|existing| existing != key);
    save_api_keys(&keys)?;
    Ok(keys)
}

pub fn update_api_key(old: &str, replacement: String) -> Result<Vec<String>, String> {
    let replacement = replacement.trim().to_string();
    if replacement.is_empty() {
        return Err("API 密钥不能为空。".to_string());
    }
    let mut keys = get_api_keys();
    let mut replaced = false;
    for existing in keys.iter_mut() {
        if existing == old {
            *existing = replacement.clone();
            replaced = true;
        }
    }
    if !replaced && !keys.contains(&replacement) {
        keys.push(replacement);
    }
    save_api_keys(&keys)?;
    Ok(keys)
}

// ── API Key → Provider binding ──────────────────────────────────────────

fn api_key_bindings_path() -> PathBuf {
    quotio_platform::app_config_dir().join("api-key-bindings.json")
}

pub fn get_api_key_bindings() -> Vec<ApiKeyBinding> {
    std::fs::read_to_string(api_key_bindings_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_api_key_bindings(bindings: &[ApiKeyBinding]) -> Result<(), String> {
    let path = api_key_bindings_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_string_pretty(bindings).map_err(|e| e.to_string())?;
    std::fs::write(&path, body).map_err(|e| e.to_string())?;
    let _ = quotio_platform::set_sensitive_permissions(&path);
    Ok(())
}

pub fn set_api_key_binding(
    api_key: String,
    provider_id: String,
) -> Result<Vec<ApiKeyBinding>, String> {
    let mut bindings = get_api_key_bindings();
    bindings.retain(|b| b.api_key != api_key);
    if !provider_id.is_empty() {
        bindings.push(ApiKeyBinding {
            api_key,
            provider_id,
        });
    }
    save_api_key_bindings(&bindings)?;
    Ok(bindings)
}

pub fn remove_api_key_binding(api_key: &str) -> Result<Vec<ApiKeyBinding>, String> {
    let mut bindings = get_api_key_bindings();
    bindings.retain(|b| b.api_key != api_key);
    save_api_key_bindings(&bindings)?;
    Ok(bindings)
}

fn load_or_create_local_management_key() -> (String, Option<String>) {
    match quotio_platform::get_credential(quotio_platform::LOCAL_MANAGEMENT_KEY_ACCOUNT) {
        Ok(Some(key)) if !key.trim().is_empty() => (key, None),
        Ok(_) => {
            let key = format!("quotio-management-{}", Uuid::new_v4());
            match quotio_platform::set_credential(
                quotio_platform::LOCAL_MANAGEMENT_KEY_ACCOUNT,
                &key,
            ) {
                Ok(()) => (key, None),
                Err(error) => (
                    key,
                    Some(format!("本地管理密钥无法写入安全存储：{}", error)),
                ),
            }
        }
        Err(error) => (
            format!("quotio-management-{}", Uuid::new_v4()),
            Some(format!("本地管理密钥无法从安全存储读取：{}", error)),
        ),
    }
}

fn secure_remote_management_key() -> Option<String> {
    quotio_platform::get_credential(quotio_platform::REMOTE_MANAGEMENT_KEY_ACCOUNT)
        .ok()
        .flatten()
        .filter(|key| !key.trim().is_empty())
}

fn credential_status(error: Option<&str>) -> CredentialStatus {
    let availability = quotio_platform::credential_availability();
    let local_key = quotio_platform::get_credential(quotio_platform::LOCAL_MANAGEMENT_KEY_ACCOUNT)
        .ok()
        .flatten();
    let remote_key = secure_remote_management_key();
    let mut message = quotio_platform::credential_status_message(&availability);
    if let Some(error) = error {
        message = format!("{} {}", message, error);
    }

    CredentialStatus {
        availability,
        local_management_key_configured: local_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty()),
        remote_management_key_configured: remote_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty()),
        remote_management_key_masked: remote_key.as_deref().map(mask_secret),
        message,
    }
}

fn models_from_management_snapshot(_snapshot: &ManagementSnapshot) -> Vec<AvailableModel> {
    Vec::new()
}

fn derive_fallback_route_states(config: &FallbackConfiguration) -> Vec<FallbackRouteState> {
    if !config.is_enabled || !config.is_route_caching_enabled {
        return Vec::new();
    }

    config
        .virtual_models
        .iter()
        .filter(|model| model.is_enabled)
        .filter_map(|model| {
            let mut entries = model.fallback_entries.clone();
            entries.sort_by_key(|entry| entry.priority);
            let current_entry = entries.first()?.clone();
            Some(FallbackRouteState {
                virtual_model_name: model.name.clone(),
                current_entry_index: 0,
                current_entry,
                last_updated_unix_seconds: quotio_platform::current_unix_seconds(),
                total_entries: entries.len(),
            })
        })
        .collect()
}

fn api_key_entries(keys: &[String]) -> Vec<ApiKeyEntry> {
    keys.iter()
        .map(|key| ApiKeyEntry {
            value: key.clone(),
            masked_value: mask_secret(key),
            source: "management".to_string(),
        })
        .collect()
}

fn request_stats_from_management(snapshot: &ManagementSnapshot) -> Option<RequestStats> {
    let stats = snapshot.usage.as_ref()?;
    let total_requests = stats
        .usage
        .as_ref()
        .and_then(|usage| usage.total_requests)
        .unwrap_or_default();
    let successful_requests = stats
        .usage
        .as_ref()
        .and_then(|usage| usage.success_count)
        .unwrap_or_default();
    let failed_requests = stats
        .failed_requests
        .or_else(|| stats.usage.as_ref().and_then(|usage| usage.failure_count))
        .unwrap_or_default();
    let total_input_tokens = stats
        .usage
        .as_ref()
        .and_then(|usage| usage.input_tokens)
        .unwrap_or_default();
    let total_output_tokens = stats
        .usage
        .as_ref()
        .and_then(|usage| usage.output_tokens)
        .unwrap_or_default();

    Some(RequestStats {
        total_requests,
        successful_requests,
        failed_requests,
        total_input_tokens,
        total_output_tokens,
        average_duration_ms: 0,
    })
}

fn apply_fallback_action(
    mut config: FallbackConfiguration,
    action: FallbackConfigAction,
) -> Result<FallbackConfiguration, ManagementCoreError> {
    match action {
        FallbackConfigAction::SetEnabled { enabled } => config.is_enabled = enabled,
        FallbackConfigAction::SetRouteCaching { enabled } => {
            config.is_route_caching_enabled = enabled;
        }
        FallbackConfigAction::AddVirtualModel { name } => {
            let name = normalized_required_name(&name, "虚拟模型名称不能为空。")?;
            ensure_unique_virtual_model_name(&config, &name, None)?;
            config.virtual_models.push(VirtualModel {
                id: Uuid::new_v4().to_string(),
                name,
                fallback_entries: Vec::new(),
                is_enabled: true,
            });
        }
        FallbackConfigAction::RenameVirtualModel { id, name } => {
            let name = normalized_required_name(&name, "虚拟模型名称不能为空。")?;
            ensure_unique_virtual_model_name(&config, &name, Some(&id))?;
            let model = find_virtual_model_mut(&mut config, &id)?;
            model.name = name;
        }
        FallbackConfigAction::RemoveVirtualModel { id } => {
            config.virtual_models.retain(|model| model.id != id);
        }
        FallbackConfigAction::ToggleVirtualModel { id, enabled } => {
            let model = find_virtual_model_mut(&mut config, &id)?;
            model.is_enabled = enabled;
        }
        FallbackConfigAction::AddEntry {
            virtual_model_id,
            provider_id,
            model_id,
        } => {
            let provider_id = normalized_required_name(&provider_id, "provider 不能为空。")?;
            let model_id = normalized_required_name(&model_id, "model 不能为空。")?;
            let model = find_virtual_model_mut(&mut config, &virtual_model_id)?;
            let priority = model
                .fallback_entries
                .iter()
                .map(|entry| entry.priority)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            model.fallback_entries.push(FallbackEntry {
                id: Uuid::new_v4().to_string(),
                provider_id,
                model_id,
                priority,
            });
        }
        FallbackConfigAction::RemoveEntry {
            virtual_model_id,
            entry_id,
        } => {
            let model = find_virtual_model_mut(&mut config, &virtual_model_id)?;
            model.fallback_entries.retain(|entry| entry.id != entry_id);
            normalize_entry_priorities(model);
        }
        FallbackConfigAction::MoveEntry {
            virtual_model_id,
            entry_id,
            direction,
        } => {
            let model = find_virtual_model_mut(&mut config, &virtual_model_id)?;
            model.fallback_entries.sort_by_key(|entry| entry.priority);
            let Some(index) = model
                .fallback_entries
                .iter()
                .position(|entry| entry.id == entry_id)
            else {
                return Err(ManagementCoreError::Unavailable(
                    "fallback entry 不存在。".to_string(),
                ));
            };
            match direction {
                FallbackEntryMoveDirection::Up if index > 0 => {
                    model.fallback_entries.swap(index, index - 1);
                }
                FallbackEntryMoveDirection::Down if index + 1 < model.fallback_entries.len() => {
                    model.fallback_entries.swap(index, index + 1);
                }
                _ => {}
            }
            normalize_entry_priorities(model);
        }
        FallbackConfigAction::Reset => config = FallbackConfiguration::default(),
    }

    Ok(config)
}

fn normalized_required_name(
    value: &str,
    empty_message: &str,
) -> Result<String, ManagementCoreError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ManagementCoreError::Unavailable(empty_message.to_string()));
    }
    Ok(trimmed.to_string())
}

fn ensure_unique_virtual_model_name(
    config: &FallbackConfiguration,
    name: &str,
    current_id: Option<&str>,
) -> Result<(), ManagementCoreError> {
    let is_duplicate = config.virtual_models.iter().any(|model| {
        current_id != Some(model.id.as_str()) && model.name.eq_ignore_ascii_case(name)
    });
    if is_duplicate {
        return Err(ManagementCoreError::Unavailable(
            "虚拟模型名称已存在。".to_string(),
        ));
    }
    Ok(())
}

fn find_virtual_model_mut<'a>(
    config: &'a mut FallbackConfiguration,
    id: &str,
) -> Result<&'a mut VirtualModel, ManagementCoreError> {
    config
        .virtual_models
        .iter_mut()
        .find(|model| model.id == id)
        .ok_or_else(|| ManagementCoreError::Unavailable("虚拟模型不存在。".to_string()))
}

fn normalize_entry_priorities(model: &mut VirtualModel) {
    model.fallback_entries.sort_by_key(|entry| entry.priority);
    for (index, entry) in model.fallback_entries.iter_mut().enumerate() {
        entry.priority = u16::try_from(index + 1).unwrap_or(u16::MAX);
    }
}

fn fallback_config_path() -> PathBuf {
    quotio_platform::app_config_dir().join("fallback.json")
}

/// Port the ProxyBridge listens on (proxy port + 100) when fallback is enabled.
fn fallback_port(proxy_port: u16) -> u16 {
    if proxy_port < 65_435 {
        proxy_port + 100
    } else {
        proxy_port - 100
    }
}

/// List CLIProxyAPI account files in the local auth dir as AuthFile entries, so
/// the Providers page can show existing accounts even when the proxy isn't
/// connected (the proxy's /auth-files is empty then).
/// Extract the account email from a parsed CLIProxyAPI credential JSON.
/// All JWT tokens a credential file carries — checks both the flat CPA format
/// (top-level `id_token`/`access_token`) and the raw Codex format (nested under
/// `tokens`).
fn credential_tokens(value: &serde_json::Value) -> Vec<String> {
    let mut tokens = Vec::new();
    for key in ["id_token", "access_token"] {
        if let Some(token) = value.get(key).and_then(|v| v.as_str()) {
            if !token.is_empty() {
                tokens.push(token.to_string());
            }
        }
        if let Some(token) = value
            .get("tokens")
            .and_then(|t| t.get(key))
            .and_then(|v| v.as_str())
        {
            if !token.is_empty() {
                tokens.push(token.to_string());
            }
        }
    }
    tokens
}

/// Stable account identity (ChatGPT `account_id`) for de-dup: top-level/nested
/// `account_id`, else the `chatgpt_account_id` claim inside any carried JWT — so
/// it recognizes the same account regardless of file format (flat CPA export or a
/// raw Codex `auth.json` whose identity only lives in the token).
fn credential_account_id(value: &serde_json::Value) -> Option<String> {
    for direct in [
        value.get("account_id"),
        value.get("tokens").and_then(|t| t.get("account_id")),
    ] {
        if let Some(id) = direct.and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return Some(id.to_string());
        }
    }
    for token in credential_tokens(value) {
        if let Some(id) = crate::quota::decode_jwt_payload(&token).and_then(|payload| {
            payload
                .get("https://api.openai.com/auth")
                .and_then(|auth| auth.get("chatgpt_account_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        }) {
            return Some(id);
        }
    }
    None
}

/// Account email: top-level/nested `email`, else the email claim inside a carried
/// JWT (handles files that don't store a top-level email).
fn credential_email(value: &serde_json::Value) -> Option<String> {
    for direct in [
        value.get("email"),
        value.get("tokens").and_then(|t| t.get("email")),
    ] {
        if let Some(email) = direct.and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return Some(email.to_string());
        }
    }
    for token in credential_tokens(value) {
        let Some(payload) = crate::quota::decode_jwt_payload(&token) else {
            continue;
        };
        let claim = payload
            .get("email")
            .and_then(|v| v.as_str())
            .or_else(|| {
                payload
                    .get("https://api.openai.com/profile")
                    .and_then(|p| p.get("email"))
                    .and_then(|v| v.as_str())
            })
            .filter(|s| !s.is_empty());
        if let Some(email) = claim {
            return Some(email.to_string());
        }
    }
    None
}

/// Extract the provider/type declared inside a credential JSON (reads the file's
/// own `type`/`provider` field, ignoring the filename so renamed files still
/// compare correctly).
fn credential_provider(value: &serde_json::Value) -> Option<String> {
    value
        .get("type")
        .or_else(|| value.get("provider"))
        .and_then(|kind| kind.as_str())
        .map(str::to_string)
        .filter(|kind| !kind.is_empty())
}

/// Remove duplicate credential files that point at the SAME login (by
/// `account_id`+email, so ChatGPT Team members — who share one account_id but
/// are separate seats — are NOT merged), keeping ONE per login: the bound-login
/// file if the group has one (its filename is referenced by settings, so deleting
/// it would break Codex launch), otherwise the most-recently-modified file. Skips
/// `glm-keys*` and non-JSON. Best-effort — fixes "re-import / re-login of the same
/// member shows two cards" without touching distinct logins/accounts.
/// Detect & convert a `sub2api-data` export into CLIProxyAPI auth objects.
///
/// sub2api nests each account's OAuth tokens under `credentials` and wraps them
/// in `{ type:"sub2api-data", accounts:[…] }`. We flatten the credentials to the
/// top level and rename to the codex-auth shape (`chatgpt_account_id`→`account_id`,
/// `expires_at`→`expired`), so the normal importer can write `codex-<email>.json`.
/// Only `platform:"openai"` → `codex` is supported for now; other platforms are
/// skipped. Returns `None` when the JSON isn't a sub2api export (so the caller
/// falls back to the existing array/object handling).
fn convert_sub2api_accounts(parsed: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    let obj = parsed.as_object()?;
    if obj.get("type").and_then(|v| v.as_str()) != Some("sub2api-data") {
        return None;
    }
    let accounts = obj.get("accounts")?.as_array()?;
    let mut out = Vec::new();
    for account in accounts {
        let Some(account) = account.as_object() else {
            continue;
        };
        let provider = match account.get("platform").and_then(|v| v.as_str()) {
            Some("openai") => "codex",
            _ => continue, // 暂只支持 openai → codex,其它平台跳过
        };
        let Some(creds) = account.get("credentials").and_then(|v| v.as_object()) else {
            continue;
        };
        // 至少要有 email(做文件名)和 access_token(可用)才转,否则跳过避免写废文件。
        let has = |key: &str| {
            creds
                .get(key)
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
        };
        if !has("email") || !has("access_token") {
            continue;
        }
        let mut auth = serde_json::Map::new();
        auth.insert(
            "type".to_string(),
            serde_json::Value::String(provider.to_string()),
        );
        for key in ["access_token", "refresh_token", "id_token", "email"] {
            if let Some(value) = creds.get(key) {
                auth.insert(key.to_string(), value.clone());
            }
        }
        if let Some(value) = creds.get("chatgpt_account_id") {
            auth.insert("account_id".to_string(), value.clone());
        }
        if let Some(value) = creds.get("expires_at") {
            auth.insert("expired".to_string(), value.clone());
        }
        auth.insert("disabled".to_string(), serde_json::Value::Bool(false));
        out.push(serde_json::Value::Object(auth));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Detect & convert an `accounts-export.json` 导出 into CLIProxyAPI codex auth objects.
///
/// 该格式形如 `{ accounts: [{ token, refreshToken, email, accountId, ... }] }`:每个账号的 OAuth
/// 令牌**扁平、驼峰命名**(`token`=access、`refreshToken`=refresh、`accountId`=account_id),且
/// **没有 `id_token`**。这里把它们重命名成 codex-auth 结构;`id_token` 写空串占位(满足
/// `is_codex_auth` 的存在性检查),CLIProxyAPI 首次请求会用 `refresh_token` 续期并补全。
/// 不是这个形状就返回 `None`(交回上层的 sub2api / 数组 / 单对象处理)。
fn convert_accounts_export(parsed: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    let obj = parsed.as_object()?;
    // sub2api 有自己的 type 标记,让它自己的转换器先处理。
    if obj.get("type").and_then(|v| v.as_str()) == Some("sub2api-data") {
        return None;
    }
    let accounts = obj.get("accounts")?.as_array()?;
    let mut out = Vec::new();
    for account in accounts {
        let Some(account) = account.as_object() else {
            continue;
        };
        let field = |key: &str| {
            account
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        };
        // 该格式特征 + 最低可用要求:access(token)+ refreshToken,且至少有 email / accountId 做文件名。
        let (Some(access), Some(refresh)) = (field("token"), field("refreshToken")) else {
            continue;
        };
        if field("email").is_none() && field("accountId").is_none() {
            continue;
        }
        let mut auth = serde_json::Map::new();
        auth.insert(
            "type".to_string(),
            serde_json::Value::String("codex".to_string()),
        );
        auth.insert(
            "access_token".to_string(),
            serde_json::Value::String(access.to_string()),
        );
        auth.insert(
            "refresh_token".to_string(),
            serde_json::Value::String(refresh.to_string()),
        );
        // 导出不带 id_token —— 空串占位,首次续期补全。
        auth.insert(
            "id_token".to_string(),
            serde_json::Value::String(String::new()),
        );
        if let Some(email) = field("email") {
            auth.insert(
                "email".to_string(),
                serde_json::Value::String(email.to_string()),
            );
        }
        if let Some(account_id) = field("accountId") {
            auth.insert(
                "account_id".to_string(),
                serde_json::Value::String(account_id.to_string()),
            );
        }
        auth.insert("disabled".to_string(), serde_json::Value::Bool(false));
        out.push(serde_json::Value::Object(auth));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 给导入的账号文件取一个稳定且唯一的标识段(用于文件名 `<provider>-<ident>.json`):
/// 优先 email,其次 account_id(顶层或 tokens 里),都没有就用内容指纹。关键是别让多份
/// 「没 email」的账号都落到同一个 `<provider>-unknown.json` 而互相覆盖(= 多选导入只进来一个)。
fn auth_file_ident(item: &serde_json::Value) -> String {
    fn sanitize(s: &str) -> String {
        s.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '@' || c == '.' || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }
    let obj = item.as_object();
    let email = obj
        .and_then(|o| o.get("email"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    if let Some(email) = email {
        return sanitize(email);
    }
    let account_id = obj
        .and_then(|o| o.get("account_id"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            obj.and_then(|o| o.get("tokens"))
                .and_then(|tokens| tokens.get("account_id"))
                .and_then(|v| v.as_str())
        })
        .filter(|s| !s.is_empty());
    if let Some(account_id) = account_id {
        return format!("aid-{}", sanitize(account_id));
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&item.to_string(), &mut hasher);
    format!("anon-{:x}", std::hash::Hasher::finish(&hasher))
}

fn dedup_codex_auth_keep_newest(dir: &std::path::Path, bound_account: &str) {
    use std::collections::HashMap;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let bound = bound_account.trim();
    let mut groups: HashMap<String, Vec<(PathBuf, std::time::SystemTime, bool)>> = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|v| v.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".json") || lower.starts_with("glm-keys") {
            continue;
        }
        let Some(value) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        else {
            continue;
        };
        // Identity = member email + provider. ChatGPT Team members are SEPARATE
        // seats that share ONE account_id but each has its OWN email, so keying on
        // email keeps members distinct (a Team's members never collide) while a
        // re-import of the SAME member (same email) collapses — INCLUDING a dead or
        // stale copy whose token can't be parsed. The previous account_id+email key
        // failed exactly there: a broken copy with no parseable account_id fell back
        // to an email-only key and never matched its healthy twin (keyed on
        // account_id+email), so duplicates piled up (the reported "导入 Team 显示重复
        // 账号"). Provider keeps the same email on two providers (codex vs gemini)
        // distinct. Fall back to account_id only when there is NO email; no identity
        // at all → leave the file alone.
        let provider = credential_provider(&value)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let identity = match credential_email(&value) {
            Some(email) => format!("{}|{}", email.to_ascii_lowercase(), provider),
            None => match credential_account_id(&value) {
                Some(id) => format!("aid:{}|{}", id.to_ascii_lowercase(), provider),
                None => continue,
            },
        };
        let stem = name.strip_suffix(".json").unwrap_or(name);
        let is_bound = !bound.is_empty() && (name == bound || stem == bound);
        let mtime = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        groups
            .entry(identity)
            .or_default()
            .push((path, mtime, is_bound));
    }
    for files in groups.into_values() {
        if files.len() < 2 {
            continue;
        }
        // Keep the bound file if present, else the newest; remove the rest.
        let keep = files.iter().position(|f| f.2).unwrap_or_else(|| {
            let mut best = 0usize;
            for (index, file) in files.iter().enumerate() {
                if file.1 > files[best].1 {
                    best = index;
                }
            }
            best
        });
        for (index, file) in files.iter().enumerate() {
            if index != keep {
                let _ = std::fs::remove_file(&file.0);
            }
        }
    }
}

/// Append failed requests (HTTP >= 400, or flagged failed) to a per-day JSONL
/// error log under the app logs dir, then prune logs older than 30 days. Best
/// effort — never fails the caller. Gives users a `errors-YYYY-MM-DD.jsonl` they
/// can hand over for diagnosis. Includes the redacted raw usage snapshot so any
/// upstream error detail the proxy reported is captured too.
pub fn append_request_errors(events: &[quotio_types::UsageEvent]) {
    use std::io::Write as _;
    let failed: Vec<&quotio_types::UsageEvent> = events
        .iter()
        .filter(|event| event.failed || event.status_code.is_some_and(|status| status >= 400))
        .collect();
    if failed.is_empty() {
        return;
    }
    let dir = quotio_platform::app_logs_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    prune_old_error_logs(&dir);

    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let path = dir.join(format!("errors-{today}.jsonl"));
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    for event in failed {
        let line = serde_json::json!({
            "ts": event.timestamp,
            "account": event.source,
            "model": event.model,
            "requested_model": event.requested_model,
            "reasoning_effort": event.reasoning_effort,
            "provider": event.provider,
            "endpoint": event.endpoint,
            "status": event.status_code,
            "latency_ms": event.latency_ms,
            "raw": event.raw_json,
        });
        let _ = writeln!(file, "{line}");
    }
}

/// Delete `errors-YYYY-MM-DD.jsonl` files whose date is more than 30 days old.
/// `YYYY-MM-DD` strings compare in chronological order, so a plain `<` works.
fn prune_old_error_logs(dir: &std::path::Path) {
    let cutoff = (chrono::Local::now() - chrono::Duration::days(30))
        .format("%Y-%m-%d")
        .to_string();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(date) = name
            .strip_prefix("errors-")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
        {
            if date < cutoff.as_str() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Open the app logs dir (where `errors-*.jsonl` live) in the OS file manager,
/// creating it first so the action works even before any error was logged.
pub fn open_logs_dir() -> Result<(), String> {
    let dir = quotio_platform::app_logs_dir();
    let _ = std::fs::create_dir_all(&dir);
    quotio_platform::open_file_manager(&dir).map_err(|error| format!("无法打开日志目录：{error}"))
}

pub fn list_local_accounts() -> Vec<AuthFile> {
    let dir = quotio_platform::proxy_auth_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".json") || lower.starts_with("glm-keys") {
            continue;
        }
        let parsed = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        // Prefer the account file's own "type"/"provider" so non-standard
        // filenames still group correctly; fall back to the filename prefix.
        let provider = parsed
            .as_ref()
            .and_then(|value| {
                value
                    .get("type")
                    .or_else(|| value.get("provider"))
                    .and_then(|kind| kind.as_str())
            })
            .filter(|kind| !kind.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| name.split('-').next().unwrap_or("").to_string());
        let email = parsed.as_ref().and_then(|value| {
            value
                .get("email")
                .and_then(|email| email.as_str())
                .map(str::to_string)
        });
        let disabled = parsed
            .as_ref()
            .and_then(|value| value.get("disabled"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let quotio_bound_login_only = parsed
            .as_ref()
            .and_then(|value| value.get("quotio_bound_login_only"))
            .and_then(|value| value.as_bool());
        let quotio_scheduler_standby = parsed
            .as_ref()
            .and_then(|value| value.get("quotio_scheduler_standby"))
            .and_then(|value| value.as_bool());
        let quotio_health_isolated = parsed
            .as_ref()
            .and_then(|value| value.get("quotio_health_isolated"))
            .and_then(|value| value.as_bool());
        let quotio_health_isolated_reason = parsed
            .as_ref()
            .and_then(|value| value.get("quotio_health_isolated_reason"))
            .and_then(|value| value.as_str())
            .map(str::to_string);
        files.push(AuthFile {
            id: name.to_string(),
            name: name.to_string(),
            provider,
            label: None,
            status: "local".to_string(),
            status_message: None,
            disabled,
            unavailable: false,
            runtime_only: Some(false),
            source: Some("local".to_string()),
            path: Some(path.display().to_string()),
            email,
            account_type: None,
            account: None,
            auth_index: None,
            created_at: None,
            updated_at: None,
            last_refresh: None,
            quotio_bound_login_only,
            quotio_scheduler_standby,
            quotio_health_isolated,
            quotio_health_isolated_reason,
            success: None,
            failed: None,
            recent_requests: None,
        });
    }
    files.sort_by(|left, right| left.name.cmp(&right.name));
    files
}

/// Bundle every CPA account credential file (`~/.cli-proxy-api/*.json`, minus the
/// GLM key file) into a single zip under `dest_dir`, for backup / moving to
/// another machine. Returns the written zip's path; errors when there's nothing
/// to export. NOTE: the zip contains live OAuth tokens — treat it as a secret.
pub fn export_auth_files(
    zip_path: &std::path::Path,
    names: Option<&[String]>,
) -> Result<String, String> {
    use std::io::Write as _;
    // names = Some 时只导这些账号(按服务商导出);None = 导全部。
    // 归一化(去 .json 后缀 + 小写)后比对,兼容代理把文件名小写化、以及传入带不带 .json。
    let normalize = |value: &str| value.trim().trim_end_matches(".json").to_ascii_lowercase();
    let only: Option<std::collections::HashSet<String>> =
        names.map(|list| list.iter().map(|name| normalize(name)).collect());
    let src = quotio_platform::proxy_auth_dir();
    let entries =
        std::fs::read_dir(&src).map_err(|error| format!("读取账号目录失败：{}", error))?;
    if let Some(parent) = zip_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建导出目录失败：{}", error))?;
    }
    let file =
        std::fs::File::create(zip_path).map_err(|error| format!("创建导出文件失败：{}", error))?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".json") || lower.starts_with("glm-keys") {
            continue;
        }
        if let Some(only) = &only {
            if !only.contains(&normalize(name)) {
                continue;
            }
        }
        let Ok(content) = std::fs::read(&path) else {
            continue;
        };
        zip.start_file(name, options)
            .map_err(|error| format!("写入压缩包失败：{}", error))?;
        zip.write_all(&content)
            .map_err(|error| format!("写入压缩包失败：{}", error))?;
        count += 1;
    }
    zip.finish()
        .map_err(|error| format!("完成压缩包失败：{}", error))?;
    if count == 0 {
        let _ = std::fs::remove_file(zip_path);
        return Err("没有可导出的账号文件".to_string());
    }
    Ok(zip_path.display().to_string())
}

fn enrich_auth_files_with_local_markers(files: &mut [AuthFile], local_accounts: &[AuthFile]) {
    for file in files {
        // Case-INSENSITIVE match: the proxy's /auth-files lowercases filenames
        // while the local auth dir keeps the original case, so an exact `==`
        // would skip enrichment for any mixed-case file (e.g. the scheduler
        // standby marker), making a parked account look user-disabled.
        let Some(local) = local_accounts
            .iter()
            .find(|local| local.name.eq_ignore_ascii_case(&file.name))
        else {
            continue;
        };
        if file.quotio_bound_login_only.is_none() {
            file.quotio_bound_login_only = local.quotio_bound_login_only;
        }
        if file.quotio_scheduler_standby.is_none() {
            file.quotio_scheduler_standby = local.quotio_scheduler_standby;
        }
        if file.quotio_health_isolated.is_none() {
            file.quotio_health_isolated = local.quotio_health_isolated;
        }
        if file.quotio_health_isolated_reason.is_none() {
            file.quotio_health_isolated_reason = local.quotio_health_isolated_reason.clone();
        }
        if local.quotio_bound_login_only == Some(true) {
            file.disabled = true;
        }
        if local.quotio_health_isolated == Some(true) {
            file.disabled = true;
        }
    }
}

/// A single API key inside a custom provider's key pool.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProviderKey {
    pub id: String,
    #[serde(default)]
    pub label: String,
    pub api_key: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_weight")]
    pub weight: u32,
}

fn default_true() -> bool {
    true
}
fn default_weight() -> u32 {
    1
}

/// A user-defined third-party provider (OpenAI/Gemini-compatible endpoint).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CustomProvider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// Legacy single key — kept for backward compat. On load, migrated to `keys`.
    #[serde(default)]
    pub api_key: String,
    pub kind: String,
    #[serde(default)]
    pub prefix: String,
    /// Key pool. If empty on load but `api_key` is set, auto-migrated.
    #[serde(default)]
    pub keys: Vec<ProviderKey>,
    #[serde(default)]
    pub default_model: String,
    /// Models this provider serves. REQUIRED for routing: CLIProxyAPI registers
    /// zero models for an api-key provider with an empty list, making it
    /// unroutable (no candidate for any model request). User-entered.
    #[serde(default)]
    pub models: Vec<String>,
    /// How this provider reaches its upstream. "" / "inherit" → use the global
    /// proxy-url (settings proxy). "direct" → bypass it (emits per-entry
    /// `proxy-url: 'direct'`, CLIProxyAPI ModeDirect). Lets a domestic interface
    /// (e.g. anyrouter) go direct while OpenAI/Anthropic still use the proxy.
    #[serde(default)]
    pub proxy_mode: String,
}

/// Parse a user-entered model list (comma / whitespace / newline separated) into
/// a trimmed, deduped Vec. Model ids never contain whitespace, so splitting on
/// any of those separators is safe.
fn parse_model_list(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let m = token.trim();
        if !m.is_empty() && !out.iter().any(|existing| existing == m) {
            out.push(m.to_string());
        }
    }
    out
}

/// Normalize the per-provider connection mode. "direct"/"none" → "direct"
/// (bypass the global proxy); anything else → "" (inherit the global proxy).
fn normalize_proxy_mode(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "direct" | "none" => "direct".to_string(),
        _ => String::new(),
    }
}

fn custom_providers_path() -> PathBuf {
    quotio_platform::app_config_dir().join("custom-providers.json")
}

pub fn list_custom_providers() -> Vec<CustomProvider> {
    let mut list: Vec<CustomProvider> = std::fs::read_to_string(custom_providers_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    // Migrate legacy single api_key → keys pool.
    let mut migrated = false;
    for provider in &mut list {
        if provider.keys.is_empty() && !provider.api_key.is_empty() {
            provider.keys.push(ProviderKey {
                id: Uuid::new_v4().to_string(),
                label: "默认".to_string(),
                api_key: provider.api_key.clone(),
                enabled: true,
                weight: 1,
            });
            provider.api_key.clear();
            migrated = true;
        }
    }
    if migrated {
        let _ = save_custom_providers(&list);
    }
    list
}

fn save_custom_providers(list: &[CustomProvider]) -> Result<(), String> {
    let path = custom_providers_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建配置目录失败：{}", error))?;
    }
    let json =
        serde_json::to_string_pretty(list).map_err(|error| format!("序列化失败：{}", error))?;
    std::fs::write(&path, json).map_err(|error| format!("写入自定义服务商失败：{}", error))
}

pub fn add_custom_provider(
    name: String,
    base_url: String,
    api_key: String,
    kind: String,
    prefix: String,
    models: String,
    proxy_mode: String,
) -> Result<Vec<CustomProvider>, String> {
    let name = name.trim();
    let base_url = base_url.trim();
    if name.is_empty() || base_url.is_empty() {
        return Err("名称和 Base URL 必填。".to_string());
    }
    let kind = kind.trim();
    let trimmed_key = api_key.trim();
    let keys = if trimmed_key.is_empty() {
        vec![]
    } else {
        vec![ProviderKey {
            id: Uuid::new_v4().to_string(),
            label: "默认".to_string(),
            api_key: trimmed_key.to_string(),
            enabled: true,
            weight: 1,
        }]
    };
    let mut list = list_custom_providers();
    list.push(CustomProvider {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        base_url: base_url.to_string(),
        api_key: String::new(),
        kind: if kind.is_empty() {
            "openai".to_string()
        } else {
            kind.to_string()
        },
        prefix: prefix.trim().to_string(),
        keys,
        default_model: String::new(),
        models: parse_model_list(&models),
        proxy_mode: normalize_proxy_mode(&proxy_mode),
    });
    save_custom_providers(&list)?;
    Ok(list)
}

pub fn delete_custom_provider(id: &str) -> Result<Vec<CustomProvider>, String> {
    let mut list = list_custom_providers();
    list.retain(|provider| provider.id != id);
    save_custom_providers(&list)?;
    Ok(list)
}

pub fn update_custom_provider(
    id: String,
    name: String,
    base_url: String,
    api_key: String,
    kind: String,
    prefix: String,
    models: String,
    proxy_mode: String,
) -> Result<Vec<CustomProvider>, String> {
    let name = name.trim();
    let base_url = base_url.trim();
    if name.is_empty() || base_url.is_empty() {
        return Err("名称和 Base URL 必填。".to_string());
    }
    let kind = kind.trim();
    let mut list = list_custom_providers();
    let Some(provider) = list.iter_mut().find(|provider| provider.id == id) else {
        return Err("未找到要编辑的服务商。".to_string());
    };
    provider.name = name.to_string();
    provider.base_url = base_url.to_string();
    // Don't overwrite key pool with legacy api_key — only set if pool is empty
    if provider.keys.is_empty() && !api_key.trim().is_empty() {
        provider.keys.push(ProviderKey {
            id: Uuid::new_v4().to_string(),
            label: "默认".to_string(),
            api_key: api_key.trim().to_string(),
            enabled: true,
            weight: 1,
        });
    }
    provider.api_key.clear();
    provider.kind = if kind.is_empty() {
        "openai".to_string()
    } else {
        kind.to_string()
    };
    provider.prefix = prefix.trim().to_string();
    provider.models = parse_model_list(&models);
    provider.proxy_mode = normalize_proxy_mode(&proxy_mode);
    save_custom_providers(&list)?;
    Ok(list)
}

pub fn add_provider_key(
    provider_id: &str,
    label: String,
    api_key: String,
) -> Result<Vec<CustomProvider>, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("API Key 不能为空。".to_string());
    }
    let mut list = list_custom_providers();
    let Some(provider) = list.iter_mut().find(|p| p.id == provider_id) else {
        return Err("未找到服务商。".to_string());
    };
    provider.keys.push(ProviderKey {
        id: Uuid::new_v4().to_string(),
        label: label.trim().to_string(),
        api_key: api_key.to_string(),
        enabled: true,
        weight: 1,
    });
    save_custom_providers(&list)?;
    Ok(list)
}

pub fn remove_provider_key(provider_id: &str, key_id: &str) -> Result<Vec<CustomProvider>, String> {
    let mut list = list_custom_providers();
    let Some(provider) = list.iter_mut().find(|p| p.id == provider_id) else {
        return Err("未找到服务商。".to_string());
    };
    provider.keys.retain(|k| k.id != key_id);
    save_custom_providers(&list)?;
    Ok(list)
}

pub fn toggle_provider_key(provider_id: &str, key_id: &str) -> Result<Vec<CustomProvider>, String> {
    let mut list = list_custom_providers();
    let Some(provider) = list.iter_mut().find(|p| p.id == provider_id) else {
        return Err("未找到服务商。".to_string());
    };
    let Some(key) = provider.keys.iter_mut().find(|k| k.id == key_id) else {
        return Err("未找到该密钥。".to_string());
    };
    key.enabled = !key.enabled;
    save_custom_providers(&list)?;
    Ok(list)
}

/// Render custom providers as CLIProxyAPI config.yaml sections so the proxy
/// loads + routes to them on start.
fn custom_providers_yaml() -> String {
    let providers = list_custom_providers();
    if providers.is_empty() {
        return String::new();
    }
    let bindings = get_api_key_bindings();
    let mut by_type: std::collections::BTreeMap<String, Vec<&CustomProvider>> =
        std::collections::BTreeMap::new();
    for provider in &providers {
        by_type
            .entry(custom_provider_yaml_type(&provider.kind))
            .or_default()
            .push(provider);
    }
    let mut out = String::from("\n# Custom Providers (managed by Quotio)\n");
    for (section, list) in &by_type {
        out.push_str(section);
        out.push_str(":\n");
        for provider in list {
            let enabled_keys: Vec<&ProviderKey> =
                provider.keys.iter().filter(|k| k.enabled).collect();
            let bound_client_keys: Vec<&str> = bindings
                .iter()
                .filter(|b| b.provider_id == provider.id)
                .map(|b| b.api_key.as_str())
                .collect();
            if section == "openai-compatibility" {
                out.push_str(&format!("  - name: {}\n", yaml_quote(&provider.name)));
                out.push_str(&format!(
                    "    base-url: {}\n",
                    yaml_quote(&provider.base_url)
                ));
                if !provider.prefix.is_empty() {
                    out.push_str(&format!("    prefix: {}\n", yaml_quote(&provider.prefix)));
                }
                // REQUIRED for routing: an empty models list registers zero models
                // (CLIProxyAPI buildOpenAICompatibilityConfigModels → nil), leaving
                // the provider unroutable — no candidate for any model request.
                if !provider.models.is_empty() {
                    out.push_str("    models:\n");
                    for model in &provider.models {
                        out.push_str(&format!("      - name: {}\n", yaml_quote(model)));
                    }
                }
                if !bound_client_keys.is_empty() {
                    out.push_str("    allowed-api-keys:\n");
                    for client_key in &bound_client_keys {
                        out.push_str(&format!("      - {}\n", yaml_quote(client_key)));
                    }
                }
                if !enabled_keys.is_empty() {
                    out.push_str("    api-key-entries:\n");
                    for key in &enabled_keys {
                        out.push_str(&format!("      - api-key: {}\n", yaml_quote(&key.api_key)));
                        // "direct" bypasses the global proxy-url for this upstream
                        // (CLIProxyAPI ModeDirect); empty inherits the global proxy.
                        if provider.proxy_mode == "direct" {
                            out.push_str("        proxy-url: 'direct'\n");
                        }
                    }
                }
            } else {
                // Non-openai types: each enabled key becomes a separate entry.
                for key in &enabled_keys {
                    out.push_str(&format!("  - api-key: {}\n", yaml_quote(&key.api_key)));
                    if !provider.base_url.is_empty() {
                        out.push_str(&format!(
                            "    base-url: {}\n",
                            yaml_quote(&provider.base_url)
                        ));
                    }
                    // "direct" bypasses the global proxy-url for this upstream.
                    if provider.proxy_mode == "direct" {
                        out.push_str("    proxy-url: 'direct'\n");
                    }
                    if !provider.prefix.is_empty() {
                        out.push_str(&format!("    prefix: {}\n", yaml_quote(&provider.prefix)));
                    }
                    // REQUIRED for routing — empty models ⇒ zero registered models
                    // ⇒ unroutable (same as the openai-compatibility branch).
                    if !provider.models.is_empty() {
                        out.push_str("    models:\n");
                        for model in &provider.models {
                            out.push_str(&format!("      - name: {}\n", yaml_quote(model)));
                        }
                    }
                    if !bound_client_keys.is_empty() {
                        out.push_str("    allowed-api-keys:\n");
                        for client_key in &bound_client_keys {
                            out.push_str(&format!("      - {}\n", yaml_quote(client_key)));
                        }
                    }
                }
            }
        }
    }
    out
}

/// Plugin id of the per-key router — must equal its dll filename stem, which is
/// how CLIProxyAPI derives the id it matches against `plugins.configs.<id>`.
const KEY_ROUTER_PLUGIN_ID: &str = "quotio-key-router";

/// Host (+ port) of a base-url, used to match a custom pool's candidate by its
/// `base_url` attribute. `https://anyrouter.top/v1` → `anyrouter.top`.
fn base_url_host(base_url: &str) -> String {
    base_url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or(base_url)
        .to_string()
}

/// Render the `plugins:` section that loads the quotio-key-router scheduler
/// plugin and maps each bound api-key to the pool it's allowed to use. Empty when
/// the plugin binary isn't staged or no api-keys are bound. `strict: true` denies
/// any unmapped key — the secure posture for an exposed/shared proxy link.
fn key_router_plugins_yaml(proxy_dir: &Path) -> String {
    let plugins_dir = proxy_dir.join("plugins");
    let dll_name = if cfg!(windows) {
        "quotio-key-router.dll"
    } else if cfg!(target_os = "macos") {
        "quotio-key-router.dylib"
    } else {
        "quotio-key-router.so"
    };
    let managed_dll = plugins_dir.join(dll_name);
    // (Re)stage the bundled plugin whenever it differs (by size) from the managed
    // copy: a fresh install that ships it under resources/proxy/<plat>/plugins/
    // gets it without manual placement, AND an app upgrade shipping a newer plugin
    // replaces the old one instead of the stale managed copy shadowing it. Mirrors
    // kiro_sidecar::resolve_binary and the proxy core.
    let bundled_dll = quotio_platform::proxy_resource_dir()
        .join("plugins")
        .join(dll_name);
    if bundled_dll.is_file() {
        let managed_len = std::fs::metadata(&managed_dll).map(|m| m.len()).ok();
        let bundled_len = std::fs::metadata(&bundled_dll).map(|m| m.len()).ok();
        if managed_len != bundled_len {
            let _ = std::fs::create_dir_all(&plugins_dir);
            let _ = std::fs::copy(&bundled_dll, &managed_dll);
        }
    }
    if !managed_dll.is_file() {
        return String::new();
    }
    let bindings = get_api_key_bindings();
    if bindings.is_empty() {
        return String::new();
    }

    let customs = list_custom_providers();
    let mut routes = String::new();
    for binding in &bindings {
        let key = yaml_quote(&binding.api_key);
        if binding.provider_id == kiro_sidecar::KIRO_PROVIDER_ID {
            // Kiro is served by a claude-api-key provider (CLIProxyAPI Provider
            // "claude") that points at the kiro-rs sidecar — pin it by base-url so
            // it's distinct from a real Anthropic pool.
            routes.push_str(&format!(
                "        - key: {key}\n          provider: 'claude'\n          base_url_contains: '{}'\n",
                kiro_sidecar::KIRO_SIDECAR_PORT
            ));
        } else if let Some(custom) = customs.iter().find(|c| c.id == binding.provider_id) {
            // A custom provider's id is an internal UUID, but CLIProxyAPI tags its
            // candidate by TYPE (e.g. "openai"), not the UUID — so match on the
            // base-url host instead, which uniquely identifies this pool.
            routes.push_str(&format!(
                "        - key: {key}\n          base_url_contains: {}\n",
                yaml_quote(&base_url_host(&custom.base_url))
            ));
        } else {
            // Built-in pools: Quotio's provider_id equals the CLIProxyAPI provider
            // type (codex, gemini, …).
            routes.push_str(&format!(
                "        - key: {key}\n          provider: {}\n",
                yaml_quote(&binding.provider_id)
            ));
        }
    }

    format!(
        "\n# Per-key pool gating (managed by Quotio — quotio-key-router plugin)\n\
         plugins:\n  enabled: true\n  dir: {}\n  configs:\n    {}:\n      \
         enabled: true\n      priority: 1\n      strict: true\n      routes:\n{}",
        yaml_quote(&plugins_dir.display().to_string()),
        KEY_ROUTER_PLUGIN_ID,
        routes
    )
}

fn custom_provider_yaml_type(kind: &str) -> String {
    match kind {
        "openai" => "openai-compatibility",
        "gemini" => "gemini-api-key",
        "claude" => "claude-api-key",
        "codex" => "codex-api-key",
        "glm" => "glm-api-key",
        other => other,
    }
    .to_string()
}

fn settings_path() -> PathBuf {
    quotio_platform::app_config_dir().join("settings.json")
}

const CODEX_PROFILES_SETTINGS_KEY: &str = "codex_profiles";

fn read_settings() -> Option<AppSettings> {
    let path = settings_path();
    let content = fs::read_to_string(path).ok()?;
    parse_settings_tolerant(&content)
}

/// 容错解析设置。直接 `from_str` 是「全有或全无」:只要某个字段格式跨版本变了
/// (典型是枚举变体改名),serde 会拒绝整份 JSON,上层 `unwrap_or_default()` 就把
/// 用户全部设置重置成默认、并在启动时写回覆盖——这正是升级后「配置被初始化」的根因。
///
/// 这里改成:先走快路径(整份能解析就直接用);否则把用户的每个字段逐个盖到默认值
/// 上,只丢弃放不进当前 schema 的字段,其余(代理、端口、语言、主题、调度规则……)
/// 原样保留。仅在罕见的格式不兼容时走慢路径,启动时跑一次,开销可忽略。
fn parse_settings_tolerant(content: &str) -> Option<AppSettings> {
    // 快路径:当前版本能完整解析。
    if let Ok(settings) = serde_json::from_str::<AppSettings>(content) {
        return Some(settings);
    }
    // 慢路径:逐字段抢救。
    let user: serde_json::Value = serde_json::from_str(content).ok()?;
    let user_obj = user.as_object()?;
    let mut merged = serde_json::to_value(AppSettings::default()).ok()?;
    let merged_obj = merged.as_object_mut()?;
    for (key, value) in user_obj {
        let previous = merged_obj.get(key).cloned();
        merged_obj.insert(key.clone(), value.clone());
        // 放进去后整体还能解析就保留;否则这个字段不兼容,回退默认。
        if serde_json::from_value::<AppSettings>(serde_json::Value::Object(merged_obj.clone()))
            .is_err()
        {
            match previous {
                Some(prev) => merged_obj.insert(key.clone(), prev),
                None => merged_obj.remove(key),
            };
        }
    }
    serde_json::from_value(merged).ok()
}

fn settings_json_for_write(
    existing_content: Option<&str>,
    settings: &AppSettings,
    allow_clear_codex_profiles: bool,
) -> serde_json::Value {
    let mut persisted = settings.clone();
    persisted.remote_management_key = None;
    let incoming = serde_json::to_value(&persisted)
        .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));

    let Some(existing_content) = existing_content else {
        return incoming;
    };
    let Ok(mut existing) = serde_json::from_str::<serde_json::Value>(existing_content) else {
        return incoming;
    };
    let (Some(existing_obj), Some(incoming_obj)) = (existing.as_object_mut(), incoming.as_object())
    else {
        return incoming;
    };

    let existing_has_profiles = existing_obj
        .get(CODEX_PROFILES_SETTINGS_KEY)
        .and_then(serde_json::Value::as_array)
        .is_some_and(|profiles| !profiles.is_empty());
    let incoming_profiles_empty = incoming_obj
        .get(CODEX_PROFILES_SETTINGS_KEY)
        .and_then(serde_json::Value::as_array)
        .is_some_and(Vec::is_empty);
    let preserve_existing_profiles =
        existing_has_profiles && incoming_profiles_empty && !allow_clear_codex_profiles;

    for (key, value) in incoming_obj {
        if preserve_existing_profiles && key == CODEX_PROFILES_SETTINGS_KEY {
            continue;
        }
        existing_obj.insert(key.clone(), value.clone());
    }
    existing
}

fn settings_json_and_settings_for_write(
    existing_content: Option<&str>,
    settings: &AppSettings,
    allow_clear_codex_profiles: bool,
) -> (serde_json::Value, AppSettings) {
    let merged = settings_json_for_write(existing_content, settings, allow_clear_codex_profiles);
    let mut fallback = settings.clone();
    fallback.remote_management_key = None;
    let written_settings = serde_json::to_string(&merged)
        .ok()
        .and_then(|content| parse_settings_tolerant(&content))
        .unwrap_or(fallback);
    (merged, written_settings)
}

fn write_settings_with_profile_clear(
    settings: &AppSettings,
    allow_clear_codex_profiles: bool,
) -> std::io::Result<AppSettings> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing_content = fs::read_to_string(&path).ok();
    let (merged, written_settings) = settings_json_and_settings_for_write(
        existing_content.as_deref(),
        settings,
        allow_clear_codex_profiles,
    );
    let content = serde_json::to_string_pretty(&merged).unwrap_or_else(|_| "{}".to_string());
    quotio_platform::write_text_file(&path, &content, true, "settings").map(|_| written_settings)
}

fn write_settings(settings: &AppSettings) -> std::io::Result<AppSettings> {
    write_settings_with_profile_clear(settings, false)
}

fn migrate_remote_management_key(settings: &mut AppSettings) -> Option<String> {
    let Some(remote_key) = settings
        .remote_management_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(ToOwned::to_owned)
    else {
        return None;
    };

    match quotio_platform::set_credential(
        quotio_platform::REMOTE_MANAGEMENT_KEY_ACCOUNT,
        &remote_key,
    ) {
        Ok(()) => {
            settings.remote_management_key = None;
            None
        }
        Err(error) => Some(format!("远程管理密钥无法迁入安全存储：{}", error)),
    }
}

/// 把旧的单套平铺 Codex 启动配置迁移成一条方案。仅在还没有任何方案、且配过绑定账号时
/// 跑一次：按旧字段合成 profiles[0]，并清空旧平铺字段（单一数据源——避免用户删光方案后
/// 下次启动又被旧字段「复活」出一条）。迁移结果在 `Default` 里随其它设置一并写回磁盘。
fn migrate_codex_profiles(settings: &mut AppSettings) {
    if !settings.codex_profiles.is_empty() {
        return;
    }
    let account = settings.codex_bound_account.trim().to_string();
    if account.is_empty() {
        return;
    }
    let launch_mode = if settings.codex_launch_mode.trim().is_empty() {
        "app".to_string()
    } else {
        settings.codex_launch_mode.trim().to_string()
    };
    let reasoning = if settings.codex_reasoning.trim().is_empty() {
        "high".to_string()
    } else {
        settings.codex_reasoning.trim().to_string()
    };
    settings
        .codex_profiles
        .push(quotio_types::CodexLaunchProfile {
            id: "migrated-default".to_string(),
            name: profile_name_from_account_key(&account),
            launch_mode,
            bound_account: account,
            keep_codex_login: false,
            proxy_url: String::new(), // 旧配置没有自定义地址,启动时回退本机端点。
            model: settings.codex_model.trim().to_string(),
            reasoning,
            api_key: settings.codex_api_key.trim().to_string(),
            dream_skin_enabled: false,
            dream_skin_mode: Default::default(),
            dream_skin_theme_id: dream_skin::DEFAULT_THEME_ID.to_string(),
        });
    // 清空旧平铺字段：迁移后以 codex_profiles 为唯一数据源。
    settings.codex_launch_mode = "app".to_string();
    settings.codex_bound_account = String::new();
    settings.codex_model = String::new();
    settings.codex_reasoning = "high".to_string();
    settings.codex_api_key = String::new();
}

/// 从账号 key（如 `codex-foo@bar.com`）提取一个友好的方案名。
fn profile_name_from_account_key(key: &str) -> String {
    let trimmed = key.trim();
    let friendly = trimmed.strip_prefix("codex-").unwrap_or(trimmed);
    if friendly.is_empty() {
        "默认方案".to_string()
    } else {
        friendly.to_string()
    }
}

fn read_fallback_configuration() -> Option<FallbackConfiguration> {
    let path = fallback_config_path();
    let content = fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn write_fallback_configuration(config: &FallbackConfiguration) -> std::io::Result<()> {
    let path = fallback_config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = serde_json::to_string_pretty(config).unwrap_or_else(|_| "{}".to_string());
    fs::write(path, content)
}

struct ProxyLifecycle {
    child: Option<Child>,
    state: ProxyState,
    paths: ProxyPaths,
    management_key: String,
    local_api_key: String,
    crash_count: u32,
    bridge: Option<crate::bridge::ProxyBridge>,
    /// 端口监听者的短 TTL 缓存：refresh 被 UI 高频轮询，避免每次都跑 netstat/tasklist。
    port_listener_cache: Option<(u16, Instant, Option<(String, String)>)>,
    /// 当前状态是否是「端口被其它程序占用」：占用解除后用它把状态收回 Stopped。
    port_conflict: bool,
    /// Kiro routes through a kiro-rs sidecar (CLIProxyAPI can't speak
    /// CodeWhisperer); started/stopped together with the core.
    kiro_sidecar: kiro_sidecar::KiroSidecar,
}

impl ProxyLifecycle {
    fn new(settings: &AppSettings, management_key: String) -> Self {
        let paths = ProxyPaths::new();
        let has_binary =
            paths.resolve_resource_binary().is_some() || paths.managed_binary_path().is_file();
        let state = if has_binary {
            state_for_paths(
                settings,
                &paths,
                ProxyStatusKind::Stopped,
                None,
                None,
                0,
                ProxyHealthState::default(),
                "代理核心尚未启动。",
            )
        } else {
            missing_binary_state(settings, &paths, 0)
        };
        Self {
            child: None,
            state,
            paths,
            management_key,
            local_api_key: load_or_create_local_api_key(),
            crash_count: 0,
            bridge: None,
            port_listener_cache: None,
            port_conflict: false,
            kiro_sidecar: kiro_sidecar::KiroSidecar::default(),
        }
    }

    /// 重刷 kiro-rs sidecar 凭据(按当前 auth_dir 里的 kiro-*.json),账号增减时随之
    /// (重)启/停 sidecar。kiro-rs 自身热加载 credentials.json,故**不重启代理核心**;
    /// 调用方应再 `write_config` 让 CLIProxyAPI(fsnotify 热加载)注册/摘除 kiro provider。
    pub fn sync_kiro_sidecar(&mut self) {
        self.kiro_sidecar.sync_and_start(&self.paths.auth_dir);
    }

    /// 带 10 秒 TTL 缓存的 [`port_listener`]。
    fn port_listener_cached(&mut self, port: u16) -> Option<(String, String)> {
        const TTL: Duration = Duration::from_secs(10);
        if let Some((cached_port, checked_at, listener)) = &self.port_listener_cache {
            if *cached_port == port && checked_at.elapsed() < TTL {
                return listener.clone();
            }
        }
        let listener = port_listener(port);
        self.port_listener_cache = Some((port, Instant::now(), listener.clone()));
        listener
    }

    fn sync_settings(&mut self, settings: &AppSettings) {
        let status = self.state.status.clone();
        let pid = self.child.as_ref().map(Child::id);
        let exit_code = self.state.exit_code;
        let health = self.state.health.clone();
        let message = self.state.message.clone();
        self.state = state_for_paths(
            settings,
            &self.paths,
            status,
            pid,
            exit_code,
            self.crash_count,
            health,
            message,
        );
    }

    fn start(&mut self, settings: &AppSettings) -> Result<(), ProxyCoreError> {
        self.refresh(settings);

        if self.child.is_some() {
            self.state = state_for_paths(
                settings,
                &self.paths,
                ProxyStatusKind::Running,
                self.child.as_ref().map(Child::id),
                None,
                self.crash_count,
                self.state.health.clone(),
                "代理核心已经在运行。",
            );
            return Ok(());
        }

        let resource_binary = self.paths.resolve_resource_binary();
        let managed_existing = self.paths.managed_binary_path();
        if resource_binary.is_none() && !managed_existing.is_file() {
            self.state = missing_binary_state(settings, &self.paths, self.crash_count);
            return Ok(());
        }

        self.state = state_for_paths(
            settings,
            &self.paths,
            ProxyStatusKind::Starting,
            None,
            None,
            self.crash_count,
            ProxyHealthState::unknown("代理进程正在启动。"),
            "正在启动代理核心。",
        );

        // Prefer a bundled resource binary (copy it into the managed dir);
        // otherwise reuse a previously downloaded managed binary.
        let managed_binary = match resource_binary {
            Some(resource) => self
                .paths
                .prepare_managed_binary(&resource)
                .map_err(|error| io_error("无法准备代理二进制", error))?,
            None => managed_existing,
        };

        self.write_config(settings)
            .map_err(|error| io_error("无法写入代理配置", error))?;

        // Bring up the Kiro sidecar (no-op unless ≥1 Kiro account); CLIProxyAPI's
        // config.yaml already references it as a claude-api-key provider.
        self.kiro_sidecar.sync_and_start(&self.paths.auth_dir);

        // Pre-flight: if proxy_port is already taken, only reclaim it when the
        // holder is OUR own orphaned proxy. A foreign process is never killed —
        // surface a clear, actionable conflict so the user can change the port.
        if let Some((_pid, holder)) = port_listener(settings.proxy_port) {
            let proxy_bin = managed_binary
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("CLIProxyAPI");
            if is_own_proxy_process_name(&holder, proxy_bin) {
                // Orphaned proxy from a previous session — reclaim the port.
                stop_proxy_on_port(settings, proxy_bin)?;
            } else {
                let message = format!(
                    "端口 {} 已被『{}』占用，无法启动代理。请在设置中改用其它端口，或关闭占用该端口的程序后重试。",
                    settings.proxy_port, holder
                );
                self.port_conflict = true;
                self.state = state_for_paths(
                    settings,
                    &self.paths,
                    ProxyStatusKind::Crashed,
                    None,
                    None,
                    self.crash_count,
                    ProxyHealthState::unhealthy(now_unix_seconds(), &message),
                    message.clone(),
                );
                return Err(ProxyCoreError::StartupFailed(message));
            }
        }
        // 预检后端口状态已变化（可能刚回收了孤儿代理），作废监听者缓存。
        self.port_listener_cache = None;
        self.port_conflict = false;

        let mut command = Command::new(&managed_binary);
        command
            .arg("-config")
            .arg(&self.paths.config_path)
            .current_dir(managed_binary.parent().unwrap_or_else(|| Path::new(".")))
            .env("TERM", "xterm-256color")
            .envs(upstream_proxy_env(settings))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        // Don't pop up a console window for the proxy core on Windows.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = command
            .spawn()
            .map_err(|error| io_error("无法启动代理进程", error))?;
        let pid = child.id();

        thread::sleep(Duration::from_millis(900));

        match child
            .try_wait()
            .map_err(|error| io_error("无法读取代理进程状态", error))?
        {
            Some(exit_status) => {
                let code = exit_status.code().unwrap_or(-1);
                self.child = None;
                self.crash_count = self.crash_count.saturating_add(1);
                self.state = state_for_paths(
                    settings,
                    &self.paths,
                    ProxyStatusKind::Crashed,
                    None,
                    Some(code),
                    self.crash_count,
                    ProxyHealthState::unhealthy(now_unix_seconds(), "代理进程启动后立即退出。"),
                    format!("代理进程启动失败，退出码：{}。", code),
                );
                return Err(ProxyCoreError::StartupFailed(format!(
                    "代理进程启动失败，退出码：{}。",
                    code
                )));
            }
            None => {
                self.child = Some(child);
                let health = self.probe_health(settings);
                let message = if health.ok == Some(true) {
                    "代理核心已启动并通过健康检查。"
                } else {
                    "代理核心已启动，但健康检查尚未通过。"
                };
                self.state = state_for_paths(
                    settings,
                    &self.paths,
                    ProxyStatusKind::Running,
                    Some(pid),
                    None,
                    self.crash_count,
                    health,
                    message,
                );
            }
        }

        // When fallback is enabled, run the ProxyBridge in front of the proxy on
        // a separate port (proxy_port + 100) so virtual-model requests get
        // resolved + retried. Default (fallback off) leaves the proxy untouched.
        self.bridge = None;
        if read_fallback_configuration()
            .map(|config| config.is_enabled)
            .unwrap_or(false)
        {
            self.bridge = crate::bridge::ProxyBridge::start(
                fallback_port(settings.proxy_port),
                settings.proxy_port,
                fallback_config_path(),
            )
            .ok();
        }

        Ok(())
    }

    /// Path where the managed proxy binary lives. The actual download happens
    /// off the core lock (so the UI never freezes), then `finalize_download`
    /// updates the state.
    fn managed_binary_path(&self) -> PathBuf {
        self.paths.managed_binary_path()
    }

    /// Mark the binary as downloaded + ready (called after the off-thread
    /// download completes).
    fn finalize_download(&mut self, tag: String, settings: &AppSettings) {
        let dest = self.paths.managed_binary_path();
        let _ = make_executable(&dest);
        let message = if tag.is_empty() {
            "代理核心已下载，可以启动。".to_string()
        } else {
            format!("代理核心 {} 已下载，可以启动。", tag)
        };
        self.state = state_for_paths(
            settings,
            &self.paths,
            ProxyStatusKind::Stopped,
            None,
            None,
            self.crash_count,
            ProxyHealthState::unknown("代理核心已就绪。"),
            message,
        );
    }

    fn stop(&mut self, settings: &AppSettings) -> Result<(), ProxyCoreError> {
        // 停止会改变端口状态，作废监听者缓存。
        self.port_listener_cache = None;
        self.refresh(settings);
        self.port_listener_cache = None;

        // 重开后没有 Child 句柄。确认接管的代理已停止，再拆除配套服务和更新界面。
        if self.child.is_none() && matches!(self.state.status, ProxyStatusKind::Running) {
            stop_proxy_on_port(settings, proxy_binary_candidates()[0])?;
        }
        if self.port_conflict {
            return Err(ProxyCoreError::StopFailed(self.state.message.clone()));
        }

        // Tear down the Kiro sidecar alongside the core.
        self.kiro_sidecar.stop();

        if let Some(mut bridge) = self.bridge.take() {
            bridge.stop();
        }

        let Some(mut child) = self.child.take() else {
            self.state = state_for_paths(
                settings,
                &self.paths,
                ProxyStatusKind::Stopped,
                None,
                None,
                self.crash_count,
                ProxyHealthState::unknown("代理核心未运行。"),
                "代理核心已停止。",
            );
            return Ok(());
        };

        let pid = child.id();
        self.state = state_for_paths(
            settings,
            &self.paths,
            ProxyStatusKind::Stopping,
            Some(pid),
            None,
            self.crash_count,
            self.state.health.clone(),
            "正在停止代理核心。",
        );

        if let Err(error) = child.kill() {
            if error.kind() != std::io::ErrorKind::InvalidInput {
                self.child = Some(child);
                self.state.status = ProxyStatusKind::Running;
                return Err(io_error("无法停止代理进程", error));
            }
        }

        let _ = child.wait();
        self.state = state_for_paths(
            settings,
            &self.paths,
            ProxyStatusKind::Stopped,
            None,
            None,
            self.crash_count,
            ProxyHealthState::unknown("代理核心已停止。"),
            "代理核心已停止。",
        );
        Ok(())
    }

    fn shutdown(&mut self, settings: &AppSettings) {
        self.kiro_sidecar.stop();
        if let Some(mut bridge) = self.bridge.take() {
            bridge.stop();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        } else if let Err(err) = stop_proxy_on_port(settings, proxy_binary_candidates()[0]) {
            eprintln!("[shutdown] {err}");
        }
    }

    fn refresh(&mut self, settings: &AppSettings) {
        let Some(child) = self.child.as_mut() else {
            // We don't own a child process, but the proxy may still be running —
            // started by a previous app session, externally, or orphaned by an
            // app restart. Probe the management endpoint; if it answers, adopt it
            // as Running so the local management API (request logs / usage stats /
            // config) works regardless of who launched the proxy.
            let health = self.probe_health(settings);
            if health.ok == Some(true) {
                // 探测返回 2xx ≠ 一定是我们的代理：对所有路径都回 200 的本地服务
                // （开发服务器等）占了端口也会命中。领养前先确认监听者进程身份，
                // 否则把别人的程序误报成「代理已启动」。
                let proxy_bin = self
                    .paths
                    .managed_binary_path()
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| "CLIProxyAPI".to_string());
                if let Some((pid, holder)) = self.port_listener_cached(settings.proxy_port) {
                    if !is_own_proxy_process_name(&holder, &proxy_bin) {
                        let message = format!(
                            "端口 {} 已被『{}』(PID {}) 占用，本地代理并未启动。请在设置中改用其它端口，或关闭该程序后重试。",
                            settings.proxy_port, holder, pid
                        );
                        self.port_conflict = true;
                        self.state = state_for_paths(
                            settings,
                            &self.paths,
                            ProxyStatusKind::Crashed,
                            None,
                            None,
                            self.crash_count,
                            ProxyHealthState::unhealthy(now_unix_seconds(), &message),
                            message.clone(),
                        );
                        return;
                    }
                }
                self.port_conflict = false;
                self.state = state_for_paths(
                    settings,
                    &self.paths,
                    ProxyStatusKind::Running,
                    None,
                    None,
                    self.crash_count,
                    health,
                    "检测到代理核心正在运行(非本会话启动)。",
                );
            } else if self.port_conflict
                || (matches!(self.state.status, ProxyStatusKind::Running)
                    && !proxy_port_accepts_connections(settings))
            {
                // 接管的代理被外部停止后，不能一直沿用 Running。
                self.port_conflict = false;
                self.port_listener_cache = None;
                self.state = state_for_paths(
                    settings,
                    &self.paths,
                    ProxyStatusKind::Stopped,
                    None,
                    None,
                    self.crash_count,
                    ProxyHealthState::unknown("代理核心未运行。"),
                    "代理核心未运行。",
                );
            } else {
                self.sync_settings(settings);
            }
            return;
        };

        match child.try_wait() {
            Ok(Some(exit_status)) => {
                let code = exit_status.code().unwrap_or(-1);
                self.child = None;
                self.crash_count = self.crash_count.saturating_add(1);
                self.state = state_for_paths(
                    settings,
                    &self.paths,
                    ProxyStatusKind::Crashed,
                    None,
                    Some(code),
                    self.crash_count,
                    ProxyHealthState::unhealthy(now_unix_seconds(), "代理进程已退出。"),
                    format!("代理进程已退出，退出码：{}。", code),
                );
            }
            Ok(None) => {
                let pid = self.child.as_ref().map(Child::id);
                self.state = state_for_paths(
                    settings,
                    &self.paths,
                    ProxyStatusKind::Running,
                    pid,
                    None,
                    self.crash_count,
                    self.state.health.clone(),
                    self.state.message.clone(),
                );
            }
            Err(error) => {
                self.state = state_for_paths(
                    settings,
                    &self.paths,
                    ProxyStatusKind::Error,
                    self.child.as_ref().map(Child::id),
                    None,
                    self.crash_count,
                    ProxyHealthState::unhealthy(now_unix_seconds(), "无法读取代理进程状态。"),
                    format!("无法读取代理进程状态：{}", error),
                );
            }
        }
    }

    fn check_health(&mut self, settings: &AppSettings) {
        self.refresh(settings);

        if self.child.is_none() {
            if !matches!(
                self.state.status,
                ProxyStatusKind::MissingBinary | ProxyStatusKind::Crashed
            ) {
                self.state.health = ProxyHealthState::unknown("代理核心未运行。");
                self.state.message = "代理核心未运行，无法执行健康检查。".to_string();
            }
            return;
        }

        let health = self.probe_health(settings);
        let message = if health.ok == Some(true) {
            "代理核心健康检查通过。"
        } else {
            "代理核心健康检查失败。"
        };
        self.state = state_for_paths(
            settings,
            &self.paths,
            ProxyStatusKind::Running,
            self.child.as_ref().map(Child::id),
            None,
            self.crash_count,
            health,
            message,
        );
    }

    fn probe_health(&self, settings: &AppSettings) -> ProxyHealthState {
        match probe_management_endpoint(settings, &self.management_key) {
            Ok(true) => ProxyHealthState::healthy(now_unix_seconds(), "管理接口可用。"),
            Ok(false) => {
                ProxyHealthState::unhealthy(now_unix_seconds(), "管理接口返回非成功状态。")
            }
            Err(message) => ProxyHealthState::unhealthy(now_unix_seconds(), message),
        }
    }

    fn write_config(&self, settings: &AppSettings) -> std::io::Result<()> {
        fs::create_dir_all(&self.paths.config_root)?;
        fs::create_dir_all(&self.paths.proxy_dir)?;
        fs::create_dir_all(&self.paths.auth_dir)?;

        let kiro_active = kiro_sidecar::kiro_account_count(&self.paths.auth_dir) > 0;

        let mut config = render_proxy_config(
            settings,
            &self.paths,
            &self.management_key,
            &self.local_api_key,
        );
        config.push_str(&custom_providers_yaml());
        // Kiro (CodeWhisperer) isn't a CLIProxyAPI provider; route it through the
        // kiro-rs sidecar, registered here as a claude-api-key provider.
        if kiro_active {
            let bound_keys: Vec<String> = get_api_key_bindings()
                .into_iter()
                .filter(|binding| binding.provider_id == kiro_sidecar::KIRO_PROVIDER_ID)
                .map(|binding| binding.api_key)
                .collect();
            config.push_str(&kiro_sidecar::provider_yaml(
                &kiro_sidecar::current_api_key(),
                &bound_keys,
            ));
        }
        // Per-key→pool gating: when api-keys are bound to pools, load the
        // quotio-key-router scheduler plugin so each key can only reach its pool.
        config.push_str(&key_router_plugins_yaml(&self.paths.proxy_dir));
        fs::write(&self.paths.config_path, config)?;
        // config.yaml 含管理密钥 + 全部客户端 api-key:Unix 上收紧到 0600,避免同机其它
        // 用户读到。Windows 为 no-op(配置目录 ACL 默认仅本用户)。保持 fs::write 写语义
        // 不变(代理在监听该文件,不用 remove+rename 的原子写以免在 Windows 撞读句柄)。
        let _ = quotio_platform::set_sensitive_permissions(&self.paths.config_path);
        Ok(())
    }
}

struct ProxyPaths {
    config_root: PathBuf,
    proxy_dir: PathBuf,
    config_path: PathBuf,
    auth_dir: PathBuf,
    resource_dir: PathBuf,
}

impl ProxyPaths {
    fn new() -> Self {
        let config_root = quotio_platform::app_config_dir();
        let proxy_dir = config_root.join("proxy");
        Self {
            config_path: config_root.join("config.yaml"),
            auth_dir: quotio_platform::proxy_auth_dir(),
            resource_dir: quotio_platform::proxy_resource_dir(),
            config_root,
            proxy_dir,
        }
    }

    fn resolve_resource_binary(&self) -> Option<PathBuf> {
        let entries = fs::read_dir(&self.resource_dir).ok()?;
        let mut files = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect::<Vec<_>>();

        files.sort();

        for candidate in proxy_binary_candidates() {
            if let Some(path) = files.iter().find(|path| file_name_eq(path, candidate)) {
                return Some(path.clone());
            }
        }

        files.into_iter().find(|path| looks_like_proxy_binary(path))
    }

    fn expected_resource_binary(&self) -> PathBuf {
        self.resource_dir.join(proxy_binary_candidates()[0])
    }

    fn managed_binary_path(&self) -> PathBuf {
        self.proxy_dir.join(proxy_binary_candidates()[0])
    }

    fn prepare_managed_binary(&self, resource_binary: &Path) -> std::io::Result<PathBuf> {
        fs::create_dir_all(&self.proxy_dir)?;
        let target = self.managed_binary_path();
        fs::copy(resource_binary, &target)?;
        make_executable(&target)?;
        Ok(target)
    }
}

fn state_for_paths(
    settings: &AppSettings,
    paths: &ProxyPaths,
    status: ProxyStatusKind,
    pid: Option<u32>,
    exit_code: Option<i32>,
    crash_count: u32,
    health: ProxyHealthState,
    message: impl Into<String>,
) -> ProxyState {
    ProxyState {
        status,
        endpoint: settings.endpoint(),
        management_endpoint: settings.management_endpoint(),
        pid,
        binary_path: Some(paths.managed_binary_path().display().to_string()),
        config_path: Some(paths.config_path.display().to_string()),
        auth_dir: Some(paths.auth_dir.display().to_string()),
        resource_dir: Some(paths.resource_dir.display().to_string()),
        exit_code,
        crash_count,
        health,
        message: message.into(),
    }
}

fn missing_binary_state(
    settings: &AppSettings,
    paths: &ProxyPaths,
    crash_count: u32,
) -> ProxyState {
    let expected_path = paths.expected_resource_binary().display().to_string();
    ProxyState {
        status: ProxyStatusKind::MissingBinary,
        endpoint: settings.endpoint(),
        management_endpoint: settings.management_endpoint(),
        pid: None,
        binary_path: Some(expected_path),
        config_path: Some(paths.config_path.display().to_string()),
        auth_dir: Some(paths.auth_dir.display().to_string()),
        resource_dir: Some(paths.resource_dir.display().to_string()),
        exit_code: None,
        crash_count,
        health: ProxyHealthState::unknown("缺少可执行文件，无法检查健康状态。"),
        message: "未找到当前平台可用的 CLIProxyAPI 二进制。".to_string(),
    }
}

fn proxy_resource_status(paths: &ProxyPaths) -> ProxyResourceStatus {
    let current_platform = quotio_platform::current_proxy_platform().to_string();
    let resource_root = paths
        .resource_dir
        .parent()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| paths.resource_dir.display().to_string());
    let expected_binary_names = proxy_binary_candidates()
        .iter()
        .map(|name| (*name).to_string())
        .collect::<Vec<_>>();
    let detected_binary_path = paths
        .resolve_resource_binary()
        .map(|path| path.display().to_string());
    let platforms = ["windows", "darwin", "linux"]
        .into_iter()
        .map(|platform| proxy_platform_resource_status(paths, platform))
        .collect::<Vec<_>>();
    let has_current_platform_binary = detected_binary_path.is_some();
    let message = if has_current_platform_binary {
        "当前平台代理二进制已就绪。"
    } else {
        "当前平台缺少代理二进制，真实运行态仍不可启动。"
    }
    .to_string();

    ProxyResourceStatus {
        current_platform,
        resource_root,
        current_resource_dir: paths.resource_dir.display().to_string(),
        expected_binary_names,
        detected_binary_path,
        has_current_platform_binary,
        platforms,
        message,
    }
}

fn proxy_platform_resource_status(
    paths: &ProxyPaths,
    platform: &str,
) -> ProxyPlatformResourceStatus {
    let directory = paths
        .resource_dir
        .parent()
        .map(|root| root.join(platform))
        .unwrap_or_else(|| paths.resource_dir.clone());
    let files = resource_file_names(&directory);
    let detected_binary_path = files
        .iter()
        .find(|file| {
            proxy_binary_candidates_for_platform(platform)
                .iter()
                .any(|candidate| file.eq_ignore_ascii_case(candidate))
        })
        .or_else(|| {
            files
                .iter()
                .find(|file| looks_like_proxy_binary_name(file, platform))
        })
        .map(|file| directory.join(file).display().to_string());

    ProxyPlatformResourceStatus {
        platform: platform.to_string(),
        directory: directory.display().to_string(),
        files,
        has_binary: detected_binary_path.is_some(),
        detected_binary_path,
    }
}

fn resource_file_names(directory: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut files = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().to_str().map(ToOwned::to_owned))
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn proxy_binary_candidates() -> &'static [&'static str] {
    proxy_binary_candidates_for_platform(quotio_platform::current_proxy_platform())
}

fn proxy_binary_candidates_for_platform(platform: &str) -> &'static [&'static str] {
    if platform == "windows" {
        &[
            "CLIProxyAPI.exe",
            "cli-proxy-api-plus.exe",
            "cli-proxy-api.exe",
            "claude-code-proxy.exe",
            "proxy.exe",
        ]
    } else {
        &[
            "CLIProxyAPI",
            "cli-proxy-api-plus",
            "cli-proxy-api",
            "claude-code-proxy",
            "proxy",
        ]
    }
}

fn file_name_eq(path: &Path, candidate: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case(candidate))
        .unwrap_or(false)
}

fn looks_like_proxy_binary(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| looks_like_proxy_binary_name(name, quotio_platform::current_proxy_platform()))
        .unwrap_or(false)
}

fn looks_like_proxy_binary_name(file_name: &str, platform: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();

    if lower.ends_with(".md")
        || lower.ends_with(".txt")
        || lower.ends_with(".json")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".sh")
    {
        return false;
    }

    if platform == "windows" {
        return lower.ends_with(".exe");
    }

    true
}

fn make_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)?;
    }

    #[cfg(not(unix))]
    {
        let _ = path;
    }

    Ok(())
}

fn render_proxy_config(
    settings: &AppSettings,
    paths: &ProxyPaths,
    management_key: &str,
    _local_api_key: &str,
) -> String {
    let keys = get_api_keys();
    let api_keys_block = if keys.is_empty() {
        "  - ''".to_string()
    } else {
        keys.iter()
            .map(|key| format!("  - {}", yaml_quote(key)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut config = format!(
        "host: {}\nport: {}\nauth-dir: {}\nproxy-url: {}\n\napi-keys:\n{}\n\nremote-management:\n  allow-remote: {}\n  secret-key: {}\n\ndebug: {}\nlogging-to-file: {}\nlogs-max-total-size-mb: {}\nusage-statistics-enabled: true\ndisable-cooling: {}\ndisable-image-generation: {}\nforce-model-prefix: {}\npassthrough-headers: {}\n\nrouting:\n  strategy: {}\n  session-affinity: {}\n  session-affinity-ttl: {}\n\nquota-exceeded:\n  switch-project: true\n  switch-preview-model: true\n\nrequest-retry: {}\nmax-retry-credentials: {}\nmax-retry-interval: {}\n",
        yaml_quote(&bind_host(settings)),
        settings.proxy_port,
        yaml_quote(&paths.auth_dir.display().to_string()),
        yaml_quote(settings.proxy_url.trim()),
        api_keys_block,
        settings.allow_remote,
        yaml_quote(management_key),
        settings.debug,
        settings.logging_to_file,
        settings.logs_max_total_size_mb,
        cooling_disabled(settings),
        image_generation_value(settings),
        settings.force_model_prefix,
        settings.passthrough_headers,
        yaml_quote(routing_strategy_value(&settings.routing_strategy)),
        settings.session_affinity,
        yaml_quote(settings.session_affinity_ttl.trim()),
        settings.request_retry,
        settings.max_retry_credentials,
        settings.max_retry_interval_seconds,
    );
    config.push_str(&render_payload_overrides(settings));
    config
}

/// Render a global `payload.override` rule from the visual model/reasoning
/// settings, so CLIProxyAPI rewrites incoming requests (force a model and/or a
/// reasoning effort) as they arrive. Returns "" when neither is configured.
fn render_payload_overrides(settings: &AppSettings) -> String {
    let reasoning = settings.reasoning_effort.trim();
    let force_model = settings.force_model.trim();
    let mut params = Vec::new();
    if !force_model.is_empty() {
        params.push(format!("        \"model\": {}", yaml_quote(force_model)));
    }
    if !reasoning.is_empty() {
        params.push(format!(
            "        \"reasoning.effort\": {}",
            yaml_quote(reasoning)
        ));
    }
    if params.is_empty() {
        return String::new();
    }
    format!(
        "\npayload:\n  override:\n    - models:\n        - name: \"*\"\n      params:\n{}\n",
        params.join("\n")
    )
}

/// 「生效冷却(是否关闭)」:用户在设置里手动关了冷却,**或**处于「顺序故障转移」模式
///(该模式要求关掉冷却,否则坏号一次失败就被惩罚性冷却、最长锁死 30 分钟,违背严格按优先
/// 级用号)。不直接改 `disable_cooling` 设置本身,避免覆盖用户的手动选择。
fn cooling_disabled(settings: &AppSettings) -> bool {
    settings.disable_cooling || settings.scheduler_rule == "priority_failover"
}

/// CLIProxyAPI 的 `disable-image-generation` 是**四态**(`false` / `true` / `chat` /
/// `passthrough`),不是布尔。开关关闭时我们写 **`passthrough`** 而不是 `false`:
///
/// - `false`(= `Off`)会让代理往**每笔 codex 请求里注入** hosted `image_generation` 工具
///   (`codex_executor.go`:`if cfg.DisableImageGeneration == Off { ensureImageGenerationTool(body) }`)。
///   新版 Codex 自带 function 工具 `image_gen.imagegen`,两者同时出现 → 上游 400
///   `Invalid Value: 'tools'. Function 'image_gen.imagegen' conflicts with a hosted tool`。
/// - `passthrough` **不注入也不剥离**,客户端 payload 原样转发;`/v1/images/*` 生图端点照常可用。
///
/// 开关打开时写 `true`(真·全局禁用:`ImagesGenerations` 直接 404)。语义也更贴开关字面意思——
/// 「不禁用」= 别动我的请求,而不是「替我注入个工具」。
fn image_generation_value(settings: &AppSettings) -> &'static str {
    if settings.disable_image_generation {
        "true"
    } else {
        "'passthrough'"
    }
}

/// 把设置里的上游代理同时交给代理子进程的 `HTTPS_PROXY` / `HTTP_PROXY`。
///
/// config.yaml 的 `proxy-url` 只管转发给上游的请求;CLIProxyAPI 后台刷新模型表(启动时 +
/// 每 3 小时拉 GitHub 上的 models.json)用的是 Go 默认 HTTP 客户端,只认这两个环境变量。
/// 不传的话,直连不了 GitHub 的网络里刷新会静默失败,模型表就一直停在核心内置的那版 ——
/// 新出的 GPT 模型既不出现在 `/v1/models`,请求时也会被拒成 `unknown provider for model`。
///
/// 不会误伤:CLIProxyAPI 的 `direct` 模式(自定义接口选「直连」)显式忽略环境变量代理,
/// Go 对 127.0.0.1 / localhost 也从不走代理(kiro-rs sidecar 照常直连)。上游代理留空,
/// 或填的是 `direct`、`none` 时什么都不设,子进程照旧继承 Quotio 自身的环境。
///
/// 只在代理进程启动时生效:运行中改了上游代理,要重启一次代理才会用新地址刷新模型表。
fn upstream_proxy_env(settings: &AppSettings) -> Vec<(&'static str, String)> {
    let proxy = settings.proxy_url.trim();
    if proxy.is_empty()
        || proxy.eq_ignore_ascii_case("direct")
        || proxy.eq_ignore_ascii_case("none")
    {
        return Vec::new();
    }
    vec![
        ("HTTPS_PROXY", proxy.to_string()),
        ("HTTP_PROXY", proxy.to_string()),
    ]
}

fn routing_strategy_value(strategy: &RoutingStrategy) -> &'static str {
    match strategy {
        RoutingStrategy::RoundRobin => "round-robin",
        RoutingStrategy::FillFirst => "fill-first",
    }
}

fn yaml_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn bind_host(settings: &AppSettings) -> String {
    if settings.allow_remote {
        return "0.0.0.0".to_string();
    }

    let host = settings.proxy_host.trim();
    if host.is_empty() {
        "127.0.0.1".to_string()
    } else {
        host.to_string()
    }
}

fn health_connect_host(settings: &AppSettings) -> String {
    let host = settings.proxy_host.trim();
    if host.is_empty() || host == "0.0.0.0" || host == "::" {
        "127.0.0.1".to_string()
    } else {
        host.to_string()
    }
}

/// Best-effort process image name for a PID on Windows (e.g. "CLIProxyAPI.exe").
#[cfg(windows)]
fn process_name_for_pid(pid: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {}", pid), "/FO", "CSV", "/NH"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    // CSV row: "Image.exe","PID",... → the first quoted field is the image name.
    text.split('"')
        .nth(1)
        .map(str::to_string)
        .filter(|name| !name.is_empty() && !name.contains("INFO"))
}

#[cfg(not(windows))]
fn process_name_for_pid(pid: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(name) = fs::read_to_string(format!("/proc/{}/comm", pid)) {
            let name = name.trim().to_string();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }

    let output = Command::new("ps")
        .args(["-p", pid, "-o", "comm="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// 只匹配 TCP 本地监听列，避免把 2831 和 28317、远端端口或 TIME_WAIT 当成目标。
#[cfg(windows)]
fn netstat_listener_pid(text: &str, port: u16) -> Option<u32> {
    let mut pids = text.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "TCP" {
            return None;
        }
        let local = fields.next()?.rsplit_once(':')?.1.parse::<u16>().ok()?;
        if local != port || fields.nth(1)? != "LISTENING" {
            return None;
        }
        fields.next()?.parse::<u32>().ok().filter(|pid| *pid > 0)
    });
    let first = pids.next()?;
    pids.all(|pid| pid == first).then_some(first)
}

#[cfg(windows)]
fn port_listener(port: u16) -> Option<(String, String)> {
    use std::os::windows::process::CommandExt;
    let output = Command::new("netstat")
        .arg("-ano")
        .creation_flags(0x0800_0000)
        .output()
        .ok()?;
    let pid = netstat_listener_pid(&String::from_utf8_lossy(&output.stdout), port)?;
    Some(windows_listener_info(pid))
}

#[cfg(windows)]
fn windows_listener_info(pid: u32) -> (String, String) {
    let pid = pid.to_string();
    let name = process_name_for_pid(&pid).unwrap_or_else(|| "未知程序".to_string());
    (pid, name)
}

/// 部分 Windows 环境下监听项的 State 是 0，netstat 不输出该行。
/// 调用方已验证该端口接受连接。查 TCP 表的本地端口、远端端口 0，排除客户端连接。
#[cfg(windows)]
fn windows_tcp_listener(port: u16) -> Option<(String, String)> {
    let script = format!(
        r#"Get-NetTCPConnection -LocalPort {port} -ErrorAction SilentlyContinue |
    Where-Object {{ $_.RemotePort -eq 0 -and $_.OwningProcess -gt 0 }} |
    Select-Object -ExpandProperty OwningProcess -Unique"#
    );
    // 首次加载 NetTCPIP 模块在系统繁忙时较慢；只在停止时查询，限制最长等待。
    let output = quotio_platform::run_command_with_timeout(
        Path::new("powershell.exe"),
        &["-NoProfile", "-NonInteractive", "-Command", &script],
        Duration::from_secs(15),
    )
    .ok()?;
    if output.timed_out || output.status_code != Some(0) {
        return None;
    }
    // 多个不同 PID 时不能安全判定归属。
    let pid = output.stdout.trim().parse::<u32>().ok()?;
    (pid != 0).then(|| windows_listener_info(pid))
}

#[cfg(not(windows))]
fn port_listener(port: u16) -> Option<(String, String)> {
    let port_filter = format!("-iTCP:{}", port);
    let output = Command::new("lsof")
        .args(["-nP", &port_filter, "-sTCP:LISTEN", "-t"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let pid = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .find(|pid| pid.chars().all(|c| c.is_ascii_digit()) && *pid != "0")?
        .to_string();
    let name = process_name_for_pid(&pid).unwrap_or_else(|| "未知程序".to_string());
    Some((pid, name))
}

/// 端口监听者的进程名是否是我们自己的代理（CLIProxyAPI）。
/// 用于区分「自家孤儿代理」和「碰巧占了端口的别人程序」。
fn is_own_proxy_process_name(holder: &str, proxy_bin: &str) -> bool {
    let holder = Path::new(holder)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let holder = normalized_process_name(holder);
    let proxy_bin = normalized_process_name(proxy_bin);
    !holder.is_empty()
        && (holder == proxy_bin
            || matches!(
                holder.as_str(),
                "cliproxyapi" | "cliproxyapiexe" | "cliproxyapiplus" | "cliproxyapiplusexe"
            ))
}

fn normalized_process_name(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn proxy_port_accepts_connections(settings: &AppSettings) -> bool {
    let host = health_connect_host(settings);
    (host.as_str(), settings.proxy_port)
        .to_socket_addrs()
        .is_ok_and(|mut addrs| {
            addrs.any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok())
        })
}

/// 仅在需要停止接管的进程时查实时 PID；不使用状态栏缓存，也不按映像名批量停止。
fn stop_proxy_on_port(settings: &AppSettings, proxy_bin: &str) -> Result<(), ProxyCoreError> {
    let port = settings.proxy_port;
    let listener = port_listener(port);
    if listener.is_none() && !proxy_port_accepts_connections(settings) {
        return Ok(());
    }
    #[cfg(windows)]
    let listener = listener.or_else(|| windows_tcp_listener(port));
    let Some((pid, holder)) = listener else {
        return Err(ProxyCoreError::StopFailed(format!(
            "端口 {port} 仍在响应，无法确认监听进程，未停止代理。"
        )));
    };
    if !is_own_proxy_process_name(&holder, proxy_bin) {
        return Err(ProxyCoreError::StopFailed(format!(
            "端口 {port} 的监听进程『{holder}』(PID {pid}) 未确认为代理，已取消停止。"
        )));
    }

    #[cfg(windows)]
    let result = {
        use std::os::windows::process::CommandExt;
        Command::new("taskkill")
            .args(["/F", "/PID", &pid, "/FI", &format!("IMAGENAME eq {holder}")])
            .creation_flags(0x0800_0000)
            .output()
    };
    #[cfg(not(windows))]
    let result = Command::new("kill").args(["-TERM", &pid]).output();

    let output = result.map_err(|error| io_error("无法执行代理停止命令", error))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while proxy_port_accepts_connections(settings) {
        if !output.status.success() || Instant::now() >= deadline {
            return Err(ProxyCoreError::StopFailed(format!(
                "代理停止失败，端口 {port} 仍在响应 (PID {pid})。请检查进程权限后重试。"
            )));
        }
        thread::sleep(Duration::from_millis(80));
    }
    Ok(())
}

/// Probe whether the Codex OAuth callback port (1455) can be bound on loopback.
/// Codex's redirect_uri is always `http://localhost:1455/auth/callback`; if 1455
/// can't be bound, the browser redirect dies with ERR_CONNECTION_REFUSED and the
/// login silently never completes. The classic Windows cause is 1455 falling in a
/// reserved *excluded* port range (Hyper-V / WSL / winnat) where nothing can bind
/// it. Returns Err with actionable guidance in that case; `AddrInUse` is treated
/// as OK (likely CLIProxyAPI's own listener from a prior attempt — a retry is
/// fine), so we only block on the genuinely fatal "can't bind at all" case.
pub fn probe_codex_oauth_port() -> Result<(), String> {
    use std::net::TcpListener;
    const PORT: u16 = 1455;
    match TcpListener::bind(("127.0.0.1", PORT)) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => Ok(()),
        Err(error) => Err(format!(
            "无法绑定 Codex 登录回调端口 1455（{error}）。\n\
             多见于 Windows 把 1455 划进了保留排除端口区间（Hyper-V / WSL / winnat），谁都绑不上——\
             浏览器跳回 http://localhost:1455/auth/callback 时会“无法访问”，登录卡住。\n\
             排查：管理员运行 `netsh int ipv4 show excludedportrange protocol=tcp`，\
             若 1455 落在某区间内，可 `net stop winnat` 再 `net start winnat` 重置，或调整保留区间后重试。"
        )),
    }
}

/// Complete an OAuth login by replaying the browser's callback request to the
/// proxy's *local* callback listener (e.g. `http://localhost:1455/auth/callback
/// ?code=...&state=...`). The browser's own redirect can be swallowed by a
/// system proxy (e.g. Karing) on loopback; issuing the GET from here connects
/// straight to the loopback listener, bypassing any proxy, so CLIProxyAPI
/// receives the `code` and performs the token exchange itself.
pub fn submit_oauth_callback(url: &str) -> Result<(), String> {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let url = url.trim();
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| "回调地址需以 http:// 开头".to_string())?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = authority.rsplit_once(':').unwrap_or((authority, "80"));
    if !matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return Err(format!(
            "出于安全考虑只允许本地回调地址（localhost/127.0.0.1），收到：{}",
            host
        ));
    }
    let port: u16 = port.parse().map_err(|_| "回调地址端口无效".to_string())?;
    let addrs: Vec<_> = format!("{}:{}", host, port)
        .to_socket_addrs()
        .map_err(|error| format!("解析回调地址失败：{}", error))?
        .collect();
    // Try every resolved address: "localhost" often resolves to IPv6 ::1 first
    // on Windows while the callback listener only binds IPv4 127.0.0.1, so a
    // single ::1 attempt would be refused (os error 10061).
    let mut stream = None;
    let mut last_err = "无可用地址".to_string();
    for addr in &addrs {
        match TcpStream::connect_timeout(addr, Duration::from_secs(5)) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(error) => last_err = format!("{}", error),
        }
    }
    let mut stream =
        stream.ok_or_else(|| format!("连接本地回调失败（{}:{}）：{}", host, port, last_err))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nAccept: */*\r\n\r\n",
        path, host, port
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("发送回调请求失败：{}", error))?;
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response); // best-effort; listener may close early
    Ok(())
}

fn probe_management_endpoint(settings: &AppSettings, management_key: &str) -> Result<bool, String> {
    let host = health_connect_host(settings);
    let address = format!("{}:{}", host, settings.proxy_port);
    let mut addrs = address
        .to_socket_addrs()
        .map_err(|error| format!("无法解析代理地址：{}", error))?;
    let Some(addr) = addrs.next() else {
        return Err("无法解析代理地址。".to_string());
    };

    let timeout = Duration::from_secs(3);
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|error| format!("无法连接代理管理接口：{}", error))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| format!("无法设置读取超时：{}", error))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| format!("无法设置写入超时：{}", error))?;

    let request = format!(
        "GET /v0/management/debug HTTP/1.1\r\nHost: {}:{}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        host, settings.proxy_port, management_key
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("无法发送健康检查请求：{}", error))?;

    let mut buffer = [0_u8; 512];
    let size = stream
        .read(&mut buffer)
        .map_err(|error| format!("无法读取健康检查响应：{}", error))?;
    let response = String::from_utf8_lossy(&buffer[..size]);

    Ok(response.starts_with("HTTP/1.1 2") || response.starts_with("HTTP/1.0 2"))
}

fn now_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use quotio_types::{ConnectionMode, MigrationPhase};

    #[test]
    fn codex_launch_requires_explicit_opt_in_to_keep_login() {
        let mut profile = quotio_types::CodexLaunchProfile::default();
        assert!(codex_launch_account(&profile, false).is_err());
        profile.bound_account = " codex-a ".into();
        assert_eq!(codex_launch_account(&profile, false).unwrap(), Some("codex-a"));
        profile.keep_codex_login = true;
        assert_eq!(codex_launch_account(&profile, false).unwrap(), None);
        profile.bound_account.clear();
        assert_eq!(codex_launch_account(&profile, false).unwrap(), None);
    }

    #[test]
    fn codex_keep_login_once_does_not_change_saved_login_or_model() {
        let profile = quotio_types::CodexLaunchProfile {
            bound_account: "original".into(),
            model: "gpt-6.3-astra".into(),
            reasoning: "ultra".into(),
            ..Default::default()
        };
        let saved = profile.clone();
        assert_eq!(codex_launch_account(&profile, true).unwrap(), None);
        assert_eq!(profile, saved);
        assert_eq!(codex_launch_account(&profile, false).unwrap(), Some("original"));
    }

    #[test]
    fn recovered_keep_login_session_has_no_bound_account() {
        let state = codex_launch::CodexLaunchSessionState {
            profile_id: "keep-login".into(),
            account_key: None,
            launch_mode: "app".into(),
            pid: None,
            phase: codex_launch::CodexLaunchPhase::Running,
        };
        let (session, profile_id, account_key) = recovered_codex_runtime(Some(state));
        assert!(session.unwrap().recovered);
        assert_eq!(profile_id.as_deref(), Some("keep-login"));
        assert_eq!(account_key, None);
    }

    #[test]
    fn prepared_launch_state_does_not_restore_runtime_identity() {
        let state = codex_launch::CodexLaunchSessionState {
            profile_id: "profile-a".to_string(),
            account_key: Some("codex-a".to_string()),
            launch_mode: "app".to_string(),
            pid: None,
            phase: codex_launch::CodexLaunchPhase::Prepared,
        };

        let (session, profile_id, account_key) = recovered_codex_runtime(Some(state));

        assert!(session.is_none());
        assert!(profile_id.is_none());
        assert!(account_key.is_none());
    }

    #[test]
    fn prepared_cleanup_success_returns_fully_inactive_runtime() {
        let state = codex_launch::CodexLaunchSessionState {
            profile_id: "profile-prepared".to_string(),
            account_key: Some("codex-prepared".to_string()),
            launch_mode: "app".to_string(),
            pid: Some(7331),
            phase: codex_launch::CodexLaunchPhase::Prepared,
        };
        let cleanup = Ok(1);

        let (session, profile_id, account_key, pending) =
            prepared_codex_runtime_after_cleanup(state, &cleanup);

        assert!(session.is_none());
        assert!(profile_id.is_none());
        assert!(account_key.is_none());
        assert!(!pending);
    }

    #[test]
    fn prepared_cleanup_failure_retains_identity_and_pending() {
        let state = codex_launch::CodexLaunchSessionState {
            profile_id: "profile-prepared".to_string(),
            account_key: Some("codex-prepared".to_string()),
            launch_mode: "cli".to_string(),
            pid: Some(7331),
            phase: codex_launch::CodexLaunchPhase::Prepared,
        };
        let cleanup = Err(ManagementCoreError::Unavailable(
            "rollback failed".to_string(),
        ));

        let (session, profile_id, account_key, pending) =
            prepared_codex_runtime_after_cleanup(state, &cleanup);

        assert!(session.is_none());
        assert_eq!(profile_id.as_deref(), Some("profile-prepared"));
        assert_eq!(account_key.as_deref(), Some("codex-prepared"));
        assert!(pending);
    }

    #[test]
    fn recovered_launch_state_restores_profile_account_mode_but_discards_pid() {
        let state = codex_launch::CodexLaunchSessionState {
            profile_id: "profile-b".to_string(),
            account_key: Some("codex-b".to_string()),
            launch_mode: "cli".to_string(),
            pid: Some(7331),
            phase: codex_launch::CodexLaunchPhase::Running,
        };

        let (session, profile_id, account_key) = recovered_codex_runtime(Some(state));

        let session = session.expect("managed launch state should restore a session");
        assert_eq!(session.launch_mode, "cli");
        assert_eq!(session.pid, None, "persisted pid must never cross restart");
        assert!(session.recovered);
        assert_eq!(profile_id.as_deref(), Some("profile-b"));
        assert_eq!(account_key.as_deref(), Some("codex-b"));
    }

    #[test]
    fn recovered_monitor_finishes_after_two_misses() {
        let mut session = codex_launch::CodexSession::recovered("app");

        assert!(!codex_monitor_observation_requires_cleanup(
            &mut session,
            false
        ));
        assert!(codex_monitor_observation_requires_cleanup(
            &mut session,
            false
        ));
    }

    #[test]
    fn fresh_unseen_monitor_never_finishes_on_misses() {
        let mut session = codex_launch::CodexSession::new(None, "app");

        assert!(!codex_monitor_observation_requires_cleanup(
            &mut session,
            false
        ));
        assert!(!codex_monitor_observation_requires_cleanup(
            &mut session,
            false
        ));
        assert_eq!(session.miss_count, 0);
    }

    #[test]
    fn recovered_monitor_becomes_normal_after_alive_observation() {
        let mut session = codex_launch::CodexSession::recovered("app");

        assert!(!codex_monitor_observation_requires_cleanup(
            &mut session,
            true
        ));
        assert!(!session.recovered);
        assert!(session.seen_running);
        assert_eq!(session.miss_count, 0);
    }

    #[test]
    fn cleanup_failure_preserves_identity_marks_pending_and_is_not_reported_complete() {
        let cleanup = Err(ManagementCoreError::Unavailable(
            "cleanup failed".to_string(),
        ));
        let mut profile_id = Some("profile-b".to_string());
        let mut account_key = Some("codex-b".to_string());
        let mut pending = false;

        assert!(!apply_codex_cleanup_outcome(
            &cleanup,
            &mut profile_id,
            &mut account_key,
            &mut pending,
        ));
        assert_eq!(profile_id.as_deref(), Some("profile-b"));
        assert_eq!(account_key.as_deref(), Some("codex-b"));
        assert!(pending);
    }

    #[test]
    fn cleanup_success_clears_identity_and_pending() {
        let cleanup = Ok(2);
        let mut profile_id = Some("profile-b".to_string());
        let mut account_key = Some("codex-b".to_string());
        let mut pending = true;

        assert!(apply_codex_cleanup_outcome(
            &cleanup,
            &mut profile_id,
            &mut account_key,
            &mut pending,
        ));
        assert!(profile_id.is_none());
        assert!(account_key.is_none());
        assert!(!pending);
    }

    #[test]
    fn recovered_cli_and_cleanup_pending_cannot_satisfy_same_profile_start() {
        let recovered_cli = codex_launch::CodexSession::recovered("cli");
        assert!(!codex_runtime_satisfies_start(
            Some(&recovered_cli),
            false,
            Some("profile-b"),
            "profile-b",
        ));

        let recovered_app = codex_launch::CodexSession::recovered("app");
        assert!(codex_runtime_satisfies_start(
            Some(&recovered_app),
            false,
            Some("profile-b"),
            "profile-b",
        ));
        assert!(!codex_runtime_satisfies_start(
            Some(&recovered_app),
            true,
            Some("profile-b"),
            "profile-b",
        ));
        assert!(!codex_runtime_satisfies_start(
            None,
            false,
            Some("profile-b"),
            "profile-b",
        ));
    }

    #[test]
    fn same_profile_start_only_restarts_inactive_proxy() {
        assert!(!proxy_needs_start(&ProxyStatusKind::Running));
        assert!(proxy_needs_start(&ProxyStatusKind::Starting));
        assert!(proxy_needs_start(&ProxyStatusKind::Stopped));
    }

    #[test]
    fn proxy_running_validation_accepts_only_running_and_preserves_message() {
        let mut proxy = ProxyState::stopped(&AppSettings::default());
        proxy.message = "proxy final state detail".to_string();

        proxy.status = ProxyStatusKind::Running;
        assert!(validate_proxy_running(&proxy).is_ok());

        for status in [
            ProxyStatusKind::Starting,
            ProxyStatusKind::Stopping,
            ProxyStatusKind::MissingBinary,
            ProxyStatusKind::Stopped,
            ProxyStatusKind::Crashed,
            ProxyStatusKind::Error,
        ] {
            proxy.status = status;
            let error = validate_proxy_running(&proxy)
                .expect_err("every non-running final status must fail Codex startup");
            assert!(error.to_string().contains("proxy final state detail"));
        }
    }

    #[test]
    fn cooling_disabled_is_manual_or_failover_without_clobbering() {
        let mut s = AppSettings::default();
        // 默认:开冷却。
        assert!(!cooling_disabled(&s));
        // 顺序故障转移 → 关冷却(即使用户没手动关)。
        s.scheduler_rule = "priority_failover".to_string();
        assert!(cooling_disabled(&s));
        // 智能调度不关冷却。
        s.scheduler_rule = "reset_soonest".to_string();
        assert!(!cooling_disabled(&s));
        // 用户手动关冷却:任何模式下都关 —— 派生不覆盖、只叠加用户的手动选择。
        s.disable_cooling = true;
        assert!(cooling_disabled(&s));
        s.scheduler_rule = "off".to_string();
        assert!(cooling_disabled(&s));
    }

    #[test]
    fn image_generation_off_renders_passthrough_not_false() {
        let mut s = AppSettings::default();
        // 开关关闭 → 'passthrough':不注入 hosted image_generation(否则和新版 Codex 自带的
        // image_gen.imagegen function 撞 → 上游 400),同时 /v1/images/* 生图端点照常可用。
        // ⚠️ 绝不能写 `false`——那是 Off,代理会主动注入工具。
        assert_eq!(image_generation_value(&s), "'passthrough'");
        // 开关打开 → true:真·全局禁用(/v1/images/* 会 404)。
        s.disable_image_generation = true;
        assert_eq!(image_generation_value(&s), "true");
    }

    #[test]
    fn upstream_proxy_reaches_the_proxy_process_environment() {
        // 模型表刷新只认环境变量:设置了上游代理就必须同时给出 HTTPS_PROXY / HTTP_PROXY。
        let settings = AppSettings {
            proxy_url: "  socks5://127.0.0.1:7891 ".to_string(),
            ..AppSettings::default()
        };
        let proxy = "socks5://127.0.0.1:7891".to_string();
        assert_eq!(
            upstream_proxy_env(&settings),
            vec![("HTTPS_PROXY", proxy.clone()), ("HTTP_PROXY", proxy)]
        );
    }

    #[test]
    fn blank_or_direct_upstream_proxy_leaves_the_environment_alone() {
        // 留空 / direct / none:不设任何变量,子进程照旧继承 Quotio 自己的环境。
        for value in ["", "   ", "direct", "NONE"] {
            let settings = AppSettings {
                proxy_url: value.to_string(),
                ..AppSettings::default()
            };
            assert!(upstream_proxy_env(&settings).is_empty(), "{value:?}");
        }
    }

    #[test]
    fn auth_import_reports_failed_writes_and_keeps_files_in_the_auth_dir() {
        let dir = std::env::temp_dir().join(format!(
            "quotio-auth-import-{}-{}",
            std::process::id(),
            now_unix_seconds()
        ));
        std::fs::create_dir(&dir).unwrap();
        let account = serde_json::json!({"type": "codex", "email": "test@example.com"});
        let file = dir.join("codex-test@example.com.json");
        AppCore::write_single_auth_import(&dir, &account, "input.json").unwrap();
        let actual: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(actual, account);
        assert!(AppCore::write_single_auth_import(&file, &account, "input.json").is_err());
        let invalid = serde_json::json!({"provider": "invalid/name"});
        assert!(AppCore::write_single_auth_import(&dir, &invalid, "input.json").is_err());
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn auth_file_ident_keeps_emailless_accounts_distinct() {
        // 两份没 email 的 codex 账号(account_id 在 tokens 里):标识必须不同,否则落到同一个
        // 文件名互相覆盖 —— 多选导入只进来一个的根因。
        let a = serde_json::json!({ "type": "codex", "tokens": { "account_id": "acc-A" } });
        let b = serde_json::json!({ "type": "codex", "tokens": { "account_id": "acc-B" } });
        assert_ne!(auth_file_ident(&a), auth_file_ident(&b));
        assert!(auth_file_ident(&a).contains("acc-A"));

        // 既无 email 也无 account_id 的两份不同内容靠指纹区分;同一份重复导入仍同名(幂等)。
        let c = serde_json::json!({ "type": "codex", "access_token": "tok-c" });
        let d = serde_json::json!({ "type": "codex", "access_token": "tok-d" });
        assert_ne!(auth_file_ident(&c), auth_file_ident(&d));
        assert_eq!(
            auth_file_ident(&c),
            auth_file_ident(&serde_json::json!({ "type": "codex", "access_token": "tok-c" }))
        );

        // 有 email 时优先用 email。
        let e = serde_json::json!({ "type": "codex", "email": "x@e.com", "tokens": { "account_id": "acc-A" } });
        assert_eq!(auth_file_ident(&e), "x@e.com");
    }

    fn quota_with_models(key: &str) -> quotio_types::AccountQuota {
        quotio_types::AccountQuota {
            provider_id: "codex".to_string(),
            account_label: key.to_string(),
            account_key: key.to_string(),
            is_forbidden: false,
            status_message: None,
            models: vec![quotio_types::QuotaModelUsage {
                model: "gpt-5".to_string(),
                used_percent: 20.0,
                remaining_percent: 80.0,
                reset_at: None,
                reset_at_unix: None,
            }],
        }
    }

    fn quota_blank(key: &str) -> quotio_types::AccountQuota {
        quotio_types::AccountQuota {
            provider_id: "codex".to_string(),
            account_label: key.to_string(),
            account_key: key.to_string(),
            is_forbidden: false,
            status_message: None,
            models: Vec::new(),
        }
    }

    #[test]
    fn store_quotas_keeps_last_good_on_transient_blank() {
        let mut core = AppCore::default();
        core.store_quotas(vec![quota_with_models("a"), quota_with_models("b")]);
        // "a" comes back blank (transient probe failure), "b" still good →
        // "a" keeps its previous numbers instead of flapping to "fetch failed".
        core.store_quotas(vec![quota_blank("a"), quota_with_models("b")]);
        let a = core
            .quotas
            .iter()
            .find(|item| item.account_key == "a")
            .unwrap();
        assert_eq!(
            a.models.len(),
            1,
            "transiently-blank 'a' keeps its previous models"
        );
        // An all-blank refresh is a real outage — stored as-is so the UI can flag it.
        core.store_quotas(vec![quota_blank("a"), quota_blank("b")]);
        assert!(
            core.quotas.iter().all(|item| item.models.is_empty()),
            "all-blank refresh stores as-is so the proxy-unreachable banner can fire"
        );
    }
    #[test]
    fn dedup_keeps_team_members_but_collapses_true_dupes() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!("quotio_dedup_team_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, email: &str, acct: &str| {
            fs::write(
                dir.join(name),
                format!(r#"{{"type":"codex","email":"{email}","account_id":"{acct}","access_token":"x"}}"#),
            )
            .unwrap();
        };
        // ChatGPT Team: two members share ONE account_id but are separate seats.
        write("a.json", "alice@x.com", "acct-1");
        write("b.json", "bob@x.com", "acct-1");
        // A genuine re-import of alice (same account_id + email) must still collapse.
        write("a2.json", "alice@x.com", "acct-1");
        // A DEAD/stale copy of alice whose account_id can't be parsed (the failing
        // ones that got disabled) must ALSO collapse into alice — these piling up was
        // the "导入 Team 显示重复账号" bug. account_id-in-key never matched this twin.
        fs::write(
            dir.join("a3.json"),
            r#"{"type":"codex","email":"alice@x.com","access_token":"x"}"#,
        )
        .unwrap();

        dedup_codex_auth_keep_newest(&dir, "");

        let remaining: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            remaining.len(),
            2,
            "alice (3 copies incl. a dead one → 1) + bob (distinct member): {remaining:?}"
        );
        assert!(
            remaining.iter().any(|n| n == "b.json"),
            "distinct Team member kept"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn convert_sub2api_maps_openai_account_to_codex_auth() {
        let input = serde_json::json!({
            "type": "sub2api-data",
            "version": 1,
            "accounts": [{
                "name": "a@x.com", "platform": "openai", "type": "oauth",
                "credentials": {
                    "access_token": "at", "refresh_token": "rt", "id_token": "it",
                    "email": "a@x.com", "chatgpt_account_id": "acc-123",
                    "expires_at": "2026-06-30T07:57:49Z", "client_id": "app_x",
                    "plan_type": "k12"
                }
            }]
        });
        let out = convert_sub2api_accounts(&input).expect("应识别为 sub2api 并转换");
        assert_eq!(out.len(), 1);
        let a = out[0].as_object().unwrap();
        assert_eq!(a.get("type").unwrap(), "codex");
        assert_eq!(a.get("account_id").unwrap(), "acc-123"); // chatgpt_account_id 改名
        assert_eq!(a.get("expired").unwrap(), "2026-06-30T07:57:49Z"); // expires_at 改名
        assert_eq!(a.get("email").unwrap(), "a@x.com");
        assert_eq!(a.get("access_token").unwrap(), "at");
        assert_eq!(a.get("disabled").unwrap(), &serde_json::Value::Bool(false));
        assert!(
            a.get("client_id").is_none(),
            "codex auth 不需要 client_id,应丢弃"
        );
        assert!(a.get("plan_type").is_none(), "plan_type 应丢弃");

        // 非 sub2api → None,走原有导入逻辑
        assert!(convert_sub2api_accounts(&serde_json::json!({"type": "codex"})).is_none());
        // 缺 access_token 的账号被跳过 → 整体无可转账号 → None
        let missing = serde_json::json!({
            "type": "sub2api-data",
            "accounts": [{ "platform": "openai", "credentials": { "email": "b@x.com" } }]
        });
        assert!(convert_sub2api_accounts(&missing).is_none());
    }

    #[test]
    fn convert_accounts_export_maps_flat_account_to_codex_auth() {
        // accounts-export.json:扁平驼峰、无 id_token。(占位字符串,不放真实凭证。)
        let input = serde_json::json!({
            "accounts": [{
                "id": "abc", "token": "access-jwt", "refreshToken": "rt-fake",
                "email": "x@example.com", "accountId": "acc-123", "status": "expired"
            }]
        });
        let out = convert_accounts_export(&input).expect("应识别 accounts-export 并转换");
        assert_eq!(out.len(), 1);
        let a = out[0].as_object().unwrap();
        assert_eq!(a.get("type").unwrap(), "codex");
        assert_eq!(a.get("access_token").unwrap(), "access-jwt"); // token → access_token
        assert_eq!(a.get("refresh_token").unwrap(), "rt-fake"); // refreshToken → refresh_token
        assert_eq!(a.get("account_id").unwrap(), "acc-123"); // accountId → account_id
        assert_eq!(a.get("email").unwrap(), "x@example.com");
        assert_eq!(a.get("id_token").unwrap(), ""); // 占位,首次续期补全
        assert_eq!(a.get("disabled").unwrap(), &serde_json::Value::Bool(false));

        // sub2api 交给它自己的转换器
        assert!(
            convert_accounts_export(&serde_json::json!({"type":"sub2api-data","accounts":[]}))
                .is_none()
        );
        // 缺 refreshToken 的账号被跳过 → 整体 None
        assert!(convert_accounts_export(
            &serde_json::json!({"accounts":[{"token":"a","email":"x@e.com"}]})
        )
        .is_none());
        // 普通 JSON 数组不是这个格式 → None(走原有逻辑)
        assert!(convert_accounts_export(&serde_json::json!([{"type":"codex"}])).is_none());
    }

    #[test]
    fn parse_settings_tolerant_salvages_valid_fields_when_one_field_is_incompatible() {
        // 模拟升级:某个枚举字段(theme)用了当前版本不认识的值 → 严格 from_str 失败。
        let json =
            r#"{ "proxy_port": 9999, "language": "zh-CN", "theme": "some_future_theme_variant" }"#;
        assert!(
            serde_json::from_str::<AppSettings>(json).is_err(),
            "坏枚举值应让严格解析失败(否则测不到容错路径)"
        );
        // 容错解析:保留有效字段,只把坏字段回退默认,而不是整份重置。
        let salvaged = parse_settings_tolerant(json).expect("应抢救出设置,而不是返回 None");
        assert_eq!(salvaged.proxy_port, 9999, "有效字段(端口)必须保留");
        assert_eq!(salvaged.language, "zh-CN", "有效字段(语言)必须保留");
        // 完全合法的设置走快路径,原样返回。
        let clean = serde_json::to_string(&AppSettings::default()).unwrap();
        assert!(parse_settings_tolerant(&clean).is_some());
    }

    #[test]
    fn parse_settings_tolerant_keeps_codex_profiles_with_missing_profile_fields() {
        // 升级时如果单条方案缺了新字段（例如 proxy_url），不能把整组 codex_profiles
        // 当成不兼容字段丢掉；缺字段按默认值补齐即可。
        let json = r#"{
            "language": "zh-CN",
            "codex_profiles": [{
                "id": "p1",
                "name": "日常",
                "launch_mode": "app",
                "bound_account": "codex-user@example.com",
                "model": "gpt-5.6-sol",
                "reasoning": "max",
                "api_key": "sk-test"
            }]
        }"#;

        let settings = parse_settings_tolerant(json).expect("应保留可修复的启动方案");

        assert_eq!(settings.codex_profiles.len(), 1);
        assert_eq!(
            settings.codex_profiles[0].bound_account,
            "codex-user@example.com"
        );
        assert_eq!(settings.codex_profiles[0].proxy_url, "");
        assert!(!settings.codex_profiles[0].dream_skin_enabled);
        assert_eq!(settings.codex_profiles[0].dream_skin_theme_id, "dream");
    }

    #[test]
    fn settings_write_merge_preserves_existing_codex_profiles_when_incoming_is_stale_empty() {
        let existing = serde_json::json!({
            "language": "zh-CN",
            "future_field": { "kept": true },
            "codex_profiles": [{
                "id": "p1",
                "name": "保留方案",
                "launch_mode": "app",
                "bound_account": "codex-user@example.com",
                "proxy_url": "",
                "model": "gpt-5.6-sol",
                "reasoning": "max",
                "api_key": "sk-test"
            }]
        })
        .to_string();
        let mut incoming = AppSettings::default();
        incoming.language = "en-US".to_string();
        incoming.codex_profiles = Vec::new();

        let merged = settings_json_for_write(Some(&existing), &incoming, false);

        assert_eq!(merged["language"], "en-US");
        assert_eq!(merged["future_field"]["kept"], true);
        assert_eq!(merged["codex_profiles"].as_array().unwrap().len(), 1);
        assert_eq!(merged["codex_profiles"][0]["name"], "保留方案");
    }

    #[test]
    fn settings_write_merge_returns_preserved_profiles_for_in_memory_state() {
        let existing = serde_json::json!({
            "codex_profiles": [{
                "id": "p1",
                "name": "保留到内存",
                "launch_mode": "app",
                "bound_account": "codex-user@example.com",
                "proxy_url": "",
                "model": "gpt-5.6-sol",
                "reasoning": "max",
                "api_key": "sk-test"
            }]
        })
        .to_string();
        let incoming = AppSettings {
            codex_profiles: Vec::new(),
            ..AppSettings::default()
        };

        let (_merged, written_settings) =
            settings_json_and_settings_for_write(Some(&existing), &incoming, false);

        assert_eq!(written_settings.codex_profiles.len(), 1);
        assert_eq!(written_settings.codex_profiles[0].name, "保留到内存");
    }

    #[test]
    fn settings_write_merge_allows_explicit_codex_profile_clear() {
        let existing = serde_json::json!({
            "codex_profiles": [{
                "id": "p1",
                "name": "待删除方案",
                "launch_mode": "app",
                "bound_account": "codex-user@example.com",
                "proxy_url": "",
                "model": "gpt-5.6-sol",
                "reasoning": "max",
                "api_key": "sk-test"
            }]
        })
        .to_string();
        let incoming = AppSettings {
            codex_profiles: Vec::new(),
            ..AppSettings::default()
        };

        let merged = settings_json_for_write(Some(&existing), &incoming, true);

        assert!(merged["codex_profiles"].as_array().unwrap().is_empty());
    }

    #[test]
    fn prune_old_error_logs_drops_only_stale_dated_files() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!("quotio_errlog_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        fs::write(dir.join("errors-2000-01-01.jsonl"), "stale").unwrap();
        fs::write(dir.join(format!("errors-{today}.jsonl")), "fresh").unwrap();
        fs::write(dir.join("native-oauth.log"), "unrelated").unwrap();

        prune_old_error_logs(&dir);

        assert!(
            !dir.join("errors-2000-01-01.jsonl").exists(),
            "30天前的删掉"
        );
        assert!(
            dir.join(format!("errors-{today}.jsonl")).exists(),
            "今天的保留"
        );
        assert!(
            dir.join("native-oauth.log").exists(),
            "非 errors-* 文件不动"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_model_list_splits_dedups_and_trims() {
        // Comma, whitespace, and newline separators all work; blanks dropped;
        // first-seen order preserved; duplicates removed.
        let got = parse_model_list("gpt-5.5, claude-sonnet-4-5\n  gpt-5.5\tkimi-k2 ,");
        assert_eq!(got, vec!["gpt-5.5", "claude-sonnet-4-5", "kimi-k2"]);
        // A list of only separators/blanks yields nothing (provider stays unroutable).
        assert!(parse_model_list("   \n , \t ").is_empty());
    }

    use std::{
        net::{TcpListener, TcpStream},
        sync::{mpsc, Arc, Mutex, TryLockError},
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn agent_config_io_lock_serializes_concurrent_operations() {
        let root =
            std::env::temp_dir().join(format!("quotio-agent-config-lock-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let target = root.join("config.toml");
        fs::write(&target, "original").unwrap();
        let namespace = format!("agent-config-lock-test-{}", Uuid::new_v4());
        let events = Arc::new(Mutex::new(Vec::new()));
        let (first_entered_tx, first_entered_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let first_events = Arc::clone(&events);
        let first_target = target.clone();
        let first_namespace = namespace.clone();

        let first = thread::spawn(move || {
            with_agent_config_io_lock(|| {
                quotio_platform::write_text_file(&first_target, "first", false, &first_namespace)
                    .unwrap();
                first_events.lock().unwrap().push("first-enter");
                first_entered_tx.send(()).unwrap();
                release_first_rx.recv().unwrap();
                first_events.lock().unwrap().push("first-exit");
            });
        });

        first_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first operation should enter the critical section");
        assert!(matches!(
            AGENT_CONFIG_IO_LOCK.try_lock(),
            Err(TryLockError::WouldBlock)
        ));

        let (second_ready_tx, second_ready_rx) = mpsc::channel();
        let second_events = Arc::clone(&events);
        let second_target = target.clone();
        let second_namespace = namespace.clone();
        let second = thread::spawn(move || {
            second_ready_tx.send(()).unwrap();
            with_agent_config_io_lock(|| {
                quotio_platform::write_text_file(
                    &second_target,
                    "second",
                    false,
                    &second_namespace,
                )
                .unwrap();
                second_events.lock().unwrap().push("second-enter");
            });
        });

        second_ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("second operation should attempt the critical section");
        release_first_tx.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();

        assert_eq!(
            events.lock().unwrap().as_slice(),
            ["first-enter", "first-exit", "second-enter"]
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "second");
        let backups = quotio_platform::list_backups(&namespace).unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read_to_string(&backups[0].path).unwrap(), "first");

        let _ = fs::remove_dir_all(&root);
        if let Some(backup_dir) = backups[0].path.parent() {
            let _ = fs::remove_dir_all(backup_dir);
        }
    }

    #[test]
    fn codex_monitor_apply_ignores_stale_generation_and_debounces() {
        let mut core = AppCore::default();
        core.codex_session = Some(codex_launch::CodexSession::new(Some(4242), "app"));
        core.codex_session_generation = 7;

        // 代数不匹配：探测期间发生过停止/重启，丢弃这次结果。
        assert!(!core.codex_monitor_apply(6, false));
        assert!(core.codex_session.is_some());

        // 活着：标记 seen_running 并清零去抖计数。
        assert!(!core.codex_monitor_apply(7, true));
        assert!(core.codex_session.as_ref().unwrap().seen_running);

        // 第一次查不到：去抖，不还原、不清会话。
        assert!(!core.codex_monitor_apply(7, false));
        assert!(core.codex_session.is_some());
        assert_eq!(core.codex_session.as_ref().unwrap().miss_count, 1);
    }

    #[test]
    fn codex_monitor_apply_waits_out_startup_grace_period() {
        let mut core = AppCore::default();
        core.codex_session = Some(codex_launch::CodexSession::new(None, "app"));
        core.codex_session_generation = 1;

        // 刚启动、还没观测到过进程：宽限期内查不到不算退出。
        assert!(!core.codex_monitor_apply(1, false));
        assert!(core.codex_session.is_some());
    }

    #[test]
    fn codex_monitor_probe_targets_match_launch_mode() {
        let mut core = AppCore::default();
        assert!(core.codex_monitor_probe().is_none());

        core.codex_session = Some(codex_launch::CodexSession::new(None, "app"));
        assert!(matches!(
            core.codex_monitor_probe(),
            Some((_, CodexMonitorProbe::AppByName))
        ));

        core.codex_session = Some(codex_launch::CodexSession::new(Some(99), "cli"));
        assert!(matches!(
            core.codex_monitor_probe(),
            Some((_, CodexMonitorProbe::CliByPid(99)))
        ));

        // CLI 模式没拿到终端 pid：无从监控。
        core.codex_session = Some(codex_launch::CodexSession::new(None, "cli"));
        assert!(core.codex_monitor_probe().is_none());
    }

    #[test]
    fn migrate_codex_profiles_seeds_one_profile_from_flat_fields() {
        let mut settings = AppSettings {
            codex_bound_account: "codex-foo@bar.com".to_string(),
            codex_launch_mode: "cli".to_string(),
            codex_model: "gpt-5.5".to_string(),
            codex_reasoning: "xhigh".to_string(),
            codex_api_key: "sk-x".to_string(),
            ..AppSettings::default()
        };
        migrate_codex_profiles(&mut settings);

        assert_eq!(settings.codex_profiles.len(), 1);
        let profile = &settings.codex_profiles[0];
        assert_eq!(profile.name, "foo@bar.com");
        assert_eq!(profile.launch_mode, "cli");
        assert_eq!(profile.bound_account, "codex-foo@bar.com");
        assert_eq!(profile.proxy_url, ""); // 旧配置没有自定义代理地址
        assert_eq!(profile.model, "gpt-5.5");
        assert_eq!(profile.reasoning, "xhigh");
        assert_eq!(profile.api_key, "sk-x");
        // 旧平铺字段已清空（单一数据源）。
        assert!(settings.codex_bound_account.is_empty());
        assert!(settings.codex_model.is_empty());

        // 已有方案时不重复迁移。
        migrate_codex_profiles(&mut settings);
        assert_eq!(settings.codex_profiles.len(), 1);
    }

    #[test]
    fn migrate_codex_profiles_noop_without_bound_account() {
        let mut settings = AppSettings::default();
        migrate_codex_profiles(&mut settings);
        assert!(settings.codex_profiles.is_empty());
    }

    fn usage_event_for_test(source: &str, failed: bool) -> quotio_types::UsageEvent {
        quotio_types::UsageEvent {
            event_hash: "h".to_string(),
            request_id: None,
            timestamp_ms: 0,
            timestamp: String::new(),
            provider: None,
            model: "m".to_string(),
            requested_model: None,
            resolved_model: None,
            endpoint: None,
            method: None,
            path: None,
            auth_type: None,
            auth_index: None,
            source: Some(source.to_string()),
            api_key_hash: None,
            input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            total_tokens: 0,
            latency_ms: 0,
            failed,
            status_code: Some(if failed { 429 } else { 200 }),
            reasoning_effort: None,
            raw_json: None,
        }
    }

    fn usage_event_status(source: &str, status_code: u16) -> quotio_types::UsageEvent {
        let mut event = usage_event_for_test(source, status_code >= 400);
        event.status_code = Some(status_code);
        event
    }

    fn codex_target_state() -> ProviderSchedulerState {
        ProviderSchedulerState {
            current: Some(("codex-a.json".to_string(), Instant::now())),
            target_label: Some("a@example.com".to_string()),
            current_reset_at: None,
            standby_count: 0,
            failure_recheck_at: None,
            consecutive_target_failures: 0,
            exhausted: Default::default(),
            order: Vec::new(),
        }
    }

    #[test]
    fn scheduler_recheck_immediate_on_auth_failure_and_debounced_on_others() {
        let mut core = AppCore::default();
        core.settings.scheduler_rule = "reset_soonest".to_string();
        core.schedulers
            .insert("codex".to_string(), codex_target_state());

        // 别的账号失败 / 目标成功:不触发。
        assert!(!core.scheduler_should_recheck_for_failures(&[
            usage_event_status("b@example.com", 401),
            usage_event_status("a@example.com", 200),
        ]));

        // 鉴权失败(401):目标第 1 次就触发。
        assert!(
            core.scheduler_should_recheck_for_failures(&[usage_event_status("a@example.com", 401)])
        );
        // 鉴权失败绕过 60s 冷却:紧接着 403 仍立即触发。
        assert!(
            core.scheduler_should_recheck_for_failures(&[usage_event_status("a@example.com", 403)])
        );

        // 非鉴权(5xx):前 2 次不切,第 3 次才切。
        core.schedulers
            .insert("codex".to_string(), codex_target_state());
        assert!(!core
            .scheduler_should_recheck_for_failures(&[usage_event_status("a@example.com", 500)]));
        assert!(!core
            .scheduler_should_recheck_for_failures(&[usage_event_status("a@example.com", 500)]));
        assert!(
            core.scheduler_should_recheck_for_failures(&[usage_event_status("a@example.com", 500)])
        );

        // 非鉴权累计中途出现一次成功 → 连击清零,需重新累计 3 次。
        core.schedulers
            .insert("codex".to_string(), codex_target_state());
        assert!(!core.scheduler_should_recheck_for_failures(&[
            usage_event_status("a@example.com", 500),
            usage_event_status("a@example.com", 500),
            usage_event_status("a@example.com", 200),
        ]));
        assert!(!core.scheduler_should_recheck_for_failures(&[
            usage_event_status("a@example.com", 500),
            usage_event_status("a@example.com", 500),
        ]));

        // 一个批次内直接攒够 3 次非鉴权失败:触发。
        core.schedulers
            .insert("codex".to_string(), codex_target_state());
        assert!(core.scheduler_should_recheck_for_failures(&[
            usage_event_status("a@example.com", 500),
            usage_event_status("a@example.com", 502),
            usage_event_status("a@example.com", 503),
        ]));

        // 规则关闭:永不触发。
        core.settings.scheduler_rule = "off".to_string();
        core.schedulers
            .insert("codex".to_string(), codex_target_state());
        assert!(!core
            .scheduler_should_recheck_for_failures(&[usage_event_status("a@example.com", 401)]));
    }

    #[test]
    fn own_proxy_listener_is_recognized_and_foreign_is_not() {
        assert!(is_own_proxy_process_name(
            "CLIProxyAPI.exe",
            "CLIProxyAPI.exe"
        ));
        assert!(is_own_proxy_process_name("cliproxyapi", "CLIProxyAPI.exe"));
        assert!(is_own_proxy_process_name(
            "cli-proxy-api",
            "CLIProxyAPI.exe"
        ));
        // 自定义二进制名：与托管二进制同名也算自己的。
        assert!(is_own_proxy_process_name("MyProxy.exe", "myproxy.exe"));
        // 别人的程序占了端口，不能当成已启动的代理。
        assert!(!is_own_proxy_process_name("node.exe", "CLIProxyAPI.exe"));
        assert!(!is_own_proxy_process_name(
            "OtherCLIProxyAPI.exe",
            "CLIProxyAPI.exe"
        ));
        assert!(!is_own_proxy_process_name("未知程序", "CLIProxyAPI.exe"));
    }

    #[cfg(windows)]
    #[test]
    fn proxy_netstat_requires_an_unambiguous_local_listener() {
        let rows = "TCP  127.0.0.1:28317  0.0.0.0:0        LISTENING   11\n\
                    TCP  127.0.0.1:9001   127.0.0.1:2831   ESTABLISHED 22\n\
                    TCP  127.0.0.1:2831   0.0.0.0:0        TIME_WAIT   0\n\
                    TCP  [::]:28317       [::]:0           LISTENING   11";
        assert_eq!(netstat_listener_pid(rows, 2831), None);
        assert_eq!(netstat_listener_pid(rows, 28317), Some(11));
        let ambiguous = format!("{rows}\nTCP [::1]:28317 [::]:0 LISTENING 12");
        assert_eq!(netstat_listener_pid(&ambiguous, 28317), None);
    }

    #[cfg(windows)]
    #[test]
    fn proxy_stop_refuses_foreign_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut settings = AppSettings::default();
        settings.proxy_port = listener.local_addr().unwrap().port();
        let result = stop_proxy_on_port(&settings, "CLIProxyAPI.exe");
        assert!(matches!(result, Err(ProxyCoreError::StopFailed(_))));
        assert!(proxy_port_accepts_connections(&settings));
    }

    #[cfg(windows)]
    #[test]
    fn proxy_stop_finds_adopted_listener_via_windows_tcp_table() {
        // 仅在独立的测试子进程中充当代理，使用系统分配的空闲端口。
        const READY: &str = "QUOTIO_TEST_PROXY_READY";
        if let Some(path) = std::env::var_os(READY) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            fs::write(path, listener.local_addr().unwrap().port().to_string()).unwrap();
            thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    if stream.read(&mut [0; 512]).is_ok_and(|n| n > 0) {
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                    }
                }
            });
            thread::sleep(Duration::from_secs(60));
            return;
        }
        struct TestChild(Child);
        impl Drop for TestChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("CLIProxyAPI.exe");
        let ready = dir.path().join("port");
        fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let child = Command::new(exe)
            .args([
                "--exact",
                "tests::proxy_stop_finds_adopted_listener_via_windows_tcp_table",
            ])
            .env(READY, &ready)
            .spawn()
            .unwrap();
        let mut child = TestChild(child);
        let mut settings = AppSettings::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        settings.proxy_port = loop {
            if let Some(port) = fs::read_to_string(&ready).ok().and_then(|s| s.parse().ok()) {
                break port;
            }
            assert!(Instant::now() < deadline, "test listener not ready");
            thread::sleep(Duration::from_millis(50));
        };
        let owner = windows_tcp_listener(settings.proxy_port).expect("Windows TCP owner");
        assert_eq!(owner.0, child.0.id().to_string());
        assert!(owner.1.eq_ignore_ascii_case("CLIProxyAPI.exe"));
        let mut proxy = ProxyLifecycle {
            child: None,
            state: ProxyState::stopped(&settings),
            paths: ProxyPaths::new(),
            management_key: "test".into(),
            local_api_key: String::new(),
            crash_count: 0,
            bridge: None,
            port_listener_cache: None,
            port_conflict: false,
            kiro_sidecar: Default::default(),
        };
        proxy.refresh(&settings);
        assert_eq!(proxy.state.status, ProxyStatusKind::Running);
        proxy.stop(&settings).unwrap();
        proxy.refresh(&settings);
        assert_eq!(proxy.state.status, ProxyStatusKind::Stopped);
        assert!(child.0.try_wait().unwrap().is_some());
        assert!(!proxy_port_accepts_connections(&settings));
    }

    #[test]
    fn proxy_resource_status_ignores_readme_only_platform_dir() {
        let temp_root =
            std::env::temp_dir().join(format!("quotio-proxy-resource-test-{}", Uuid::new_v4()));
        let platform_dir = temp_root.join(quotio_platform::current_proxy_platform());
        fs::create_dir_all(&platform_dir).expect("platform resource dir should be created");
        fs::write(platform_dir.join("README.md"), "placeholder")
            .expect("placeholder should be written");

        let paths = ProxyPaths {
            config_root: temp_root.join("config"),
            proxy_dir: temp_root.join("managed"),
            config_path: temp_root.join("config").join("config.yaml"),
            auth_dir: temp_root.join("auth"),
            resource_dir: platform_dir,
        };

        let status = proxy_resource_status(&paths);

        assert!(!status.has_current_platform_binary);
        assert!(status.detected_binary_path.is_none());
        assert!(status.platforms.iter().any(|platform| {
            platform.platform == quotio_platform::current_proxy_platform()
                && !platform.has_binary
                && platform.files == vec!["README.md".to_string()]
        }));

        let _ = fs::remove_dir_all(temp_root);
    }

    #[tokio::test]
    async fn app_core_rejects_local_management_refresh_when_proxy_is_not_running() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("unused port should bind");
        let unused_port = listener
            .local_addr()
            .expect("unused port should have local address")
            .port();
        drop(listener);

        let mut core = AppCore::default();
        core.settings.connection_mode = ConnectionMode::Local;
        core.settings.proxy_port = unused_port;
        core.settings.remote_endpoint_url = None;
        core.settings.remote_management_key = None;
        core.proxy.sync_settings(&core.settings);

        let error = core
            .management_client()
            .expect_err("local management should require a running proxy");

        assert!(error.to_string().contains("代理核心未运行"));
    }

    /// Redirects [`api_keys_path`] to a throwaway temp file seeded with `keys`, so
    /// management-snapshot tests assert against the fixture instead of the developer's
    /// real on-disk `api-keys.json`. Restores the override and deletes the temp dir on
    /// drop (even on panic). The override is process-global, so only one fixture may be
    /// live at a time — fine while a single test uses it.
    struct ApiKeysFixture {
        dir: PathBuf,
    }

    impl ApiKeysFixture {
        fn new(keys: &[&str]) -> Self {
            let dir = std::env::temp_dir().join(format!("quotio-api-keys-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("fixture temp dir should be creatable");
            let body = serde_json::to_string(keys).expect("fixture keys should serialize");
            fs::write(dir.join("api-keys.json"), body).expect("fixture api-keys.json should write");
            set_api_keys_path_override(Some(dir.join("api-keys.json")));
            Self { dir }
        }
    }

    impl Drop for ApiKeysFixture {
        fn drop(&mut self) {
            set_api_keys_path_override(None);
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn app_core_refreshes_management_snapshot_from_configured_endpoint() {
        // Isolate from the real on-disk api-keys file so `state.api_keys` reflects this
        // fixture, not whatever proxy key the developer has configured locally.
        let _api_keys = ApiKeysFixture::new(&["sk-local-secret"]);
        let server = FakeManagementServer::new(vec![
            FakeResponse::json(
                200,
                r#"{"files":[{"id":"claude-1","name":"claude-user.json","provider":"claude","status":"ready","disabled":false,"unavailable":false}]}"#,
            ),
            FakeResponse::json(
                200,
                r#"{"usage":{"total_requests":5,"success_count":4,"failure_count":1,"input_tokens":30,"output_tokens":20},"failed_requests":1}"#,
            ),
            FakeResponse::json(200, r#"{"api-keys":["sk-local-secret"]}"#),
            FakeResponse::json(
                200,
                r#"{"debug":true,"routing-strategy":"fill-first","request-retry":4,"max-retry-interval":45,"request-log":true}"#,
            ),
            FakeResponse::json(
                200,
                r#"{"lines":["started"],"line-count":1,"latest-timestamp":10}"#,
            ),
        ]);
        let mut core = AppCore::default();
        core.settings.connection_mode = ConnectionMode::Remote;
        core.settings.remote_endpoint_url = Some(server.base_url());
        core.settings.remote_management_key = Some("remote-secret".to_string());
        core.proxy.sync_settings(&core.settings);

        let client = core
            .management_client()
            .expect("configured management endpoint should create a client");
        let snapshot = client
            .refresh_snapshot()
            .await
            .expect("management snapshot should refresh");
        let state = core.apply_management_snapshot(snapshot);

        assert_eq!(state.migration_phase, MigrationPhase::PlatformAdapters);
        assert_eq!(state.management.auth_files.len(), 1);
        assert_eq!(state.auth_files.len(), 1);
        assert_eq!(state.management.api_keys, vec!["sk-local-secret"]);
        assert_eq!(state.api_keys[0].masked_value, "sk-l••••cret");
        assert_eq!(
            state
                .request_stats
                .as_ref()
                .map(|stats| stats.total_requests),
            Some(5)
        );
        assert_eq!(
            state
                .management
                .config
                .as_ref()
                .and_then(|config| config.routing_strategy.as_deref()),
            Some("fill-first")
        );

        let requests = server.requests();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.path.as_str())
                .collect::<Vec<_>>(),
            vec![
                "/v0/management/auth-files",
                "/v0/management/usage",
                "/v0/management/api-keys",
                "/v0/management/config",
                "/v0/management/logs",
            ]
        );
        assert!(requests.iter().all(|request| request
            .headers
            .iter()
            .any(|header| header == "Authorization: Bearer remote-secret")));
    }

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        path: String,
        headers: Vec<String>,
    }

    #[derive(Clone, Debug)]
    struct FakeResponse {
        status: u16,
        body: String,
    }

    impl FakeResponse {
        fn json(status: u16, body: &str) -> Self {
            Self {
                status,
                body: body.to_string(),
            }
        }
    }

    struct FakeManagementServer {
        address: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl FakeManagementServer {
        fn new(responses: Vec<FakeResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("fake server should bind");
            let address = listener.local_addr().unwrap().to_string();
            listener.set_nonblocking(true).unwrap();

            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured_requests = Arc::clone(&requests);
            let expected_count = responses.len();

            let handle = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut responses = responses.into_iter();

                while captured_requests.lock().unwrap().len() < expected_count
                    && Instant::now() < deadline
                {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let Some(response) = responses.next() else {
                                break;
                            };
                            let request = read_request(&mut stream);
                            captured_requests.lock().unwrap().push(request);
                            write_response(&mut stream, response);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                address,
                requests,
                handle: Some(handle),
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.address)
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for FakeManagementServer {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn read_request(stream: &mut TcpStream) -> RecordedRequest {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout should be set");
        let mut buffer = [0_u8; 4096];
        let size = stream
            .read(&mut buffer)
            .expect("request should be readable");
        let raw = String::from_utf8_lossy(&buffer[..size]);
        let (head, _) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default();
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let headers = lines.map(ToOwned::to_owned).collect();

        RecordedRequest { path, headers }
    }

    fn write_response(stream: &mut TcpStream, response: FakeResponse) {
        let status_text = match response.status {
            200 => "OK",
            404 => "Not Found",
            _ => "Error",
        };
        let payload = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response.status,
            status_text,
            response.body.len(),
            response.body
        );
        stream
            .write_all(payload.as_bytes())
            .expect("response should be writable");
    }
}
