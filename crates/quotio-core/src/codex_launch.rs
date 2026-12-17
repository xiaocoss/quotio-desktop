//! Codex 一键启动：探测 Codex 桌面应用、把选中账号凭证注入 `~/.codex/auth.json`、启动 App 或 CLI。
//!
//! 「绑定账号」只为让 Codex 桌面应用能登录启动；实际请求走 Quotio 代理
//! （`~/.codex/config.toml` 的 cliproxyapi provider），绑定的号本身不参与额度调用。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

const LAUNCH_BACKUP_FILE: &str = "quotio-launch-backup.json";
const BOUND_LOGIN_ONLY_FIELD: &str = "quotio_bound_login_only";
const PREVIOUS_DISABLED_FIELD: &str = "quotio_previous_disabled";

/// Windows：让子进程不弹出黑色控制台窗口（用于 powershell/taskkill 这类后台调用）。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 新建一个不弹控制台窗口的 Command（仅 Windows 加标志；其它平台原样）。
fn quiet_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(target_os = "windows")]
fn push_unique_powershell_candidate(
    candidates: &mut Vec<PathBuf>,
    seen: &mut std::collections::BTreeSet<String>,
    candidate: PathBuf,
) {
    let key = candidate
        .to_string_lossy()
        .replace('/', "\\")
        .to_lowercase();
    if seen.insert(key) {
        candidates.push(candidate);
    }
}

#[cfg(target_os = "windows")]
fn powershell_candidates_from_roots(
    system_root: Option<&Path>,
    program_files: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if let Some(root) = system_root {
        for directory in ["System32", "Sysnative"] {
            let candidate = root
                .join(directory)
                .join("WindowsPowerShell/v1.0/powershell.exe");
            if candidate.is_file() {
                push_unique_powershell_candidate(&mut candidates, &mut seen, candidate);
            }
        }
    }
    push_unique_powershell_candidate(&mut candidates, &mut seen, PathBuf::from("powershell.exe"));
    if let Some(root) = program_files {
        let candidate = root.join("PowerShell/7/pwsh.exe");
        if candidate.is_file() {
            push_unique_powershell_candidate(&mut candidates, &mut seen, candidate);
        }
    }
    push_unique_powershell_candidate(&mut candidates, &mut seen, PathBuf::from("pwsh.exe"));
    candidates
}

#[cfg(target_os = "windows")]
fn windows_powershell_candidates() -> Vec<PathBuf> {
    let system_root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from);
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    powershell_candidates_from_roots(system_root.as_deref(), program_files.as_deref())
}

#[cfg(target_os = "windows")]
fn try_powershell_candidates<T, F>(
    candidates: &[PathBuf],
    mut execute: F,
) -> Result<(PathBuf, T), String>
where
    F: FnMut(&Path) -> std::io::Result<T>,
{
    let mut attempted = Vec::new();
    for candidate in candidates {
        attempted.push(candidate.display().to_string());
        match execute(candidate) {
            Ok(value) => return Ok((candidate.clone(), value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "调用 PowerShell 失败（{}）: {}",
                    candidate.display(),
                    error
                ));
            }
        }
    }
    Err(format!(
        "未找到可用的 PowerShell（已尝试：{}）。请启用 Windows PowerShell 或安装 PowerShell 7。",
        attempted.join("、")
    ))
}

// ---------- 路径 ----------

fn codex_home() -> PathBuf {
    quotio_platform::expand_home_path("~/.codex")
}

fn codex_auth_path() -> PathBuf {
    codex_home().join("auth.json")
}

fn codex_config_path() -> PathBuf {
    codex_home().join("config.toml")
}

fn codex_launch_backup_path() -> PathBuf {
    codex_home().join(LAUNCH_BACKUP_FILE)
}

fn proxy_auth_dir() -> PathBuf {
    quotio_platform::expand_home_path("~/.cli-proxy-api")
}

fn proxy_account_path_in(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

// ---------- App 探测 ----------

/// macOS 上 Codex 桌面应用可能的 `.app` 外壳名。改名过渡期两者都可能出现，
/// 且**外壳名和里面的主程序名不一定一致**（真机实测有 `Codex.app` 里主程序叫
/// `ChatGPT`），所以只按外壳名定位，主程序名一律从 `Contents/MacOS` 里实读，别写死配对。
const MACOS_CODEX_APP_BUNDLE_NAMES: [&str; 2] = ["Codex.app", "ChatGPT.app"];

/// 从给定根目录里找 Codex/ChatGPT 桌面应用。
/// WindowsApps 风格根目录里只找 OpenAI.Codex 桌面包，返回版本号最高的有效程序；
/// macOS 应用目录里找 `Codex.app` 或新名称 `ChatGPT.app`。纯函数，便于测试。
pub fn detect_codex_app_path_in(roots: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if !name.starts_with("openai.codex_") {
                continue;
            }
            let candidate = entry.path().join("app").join("Codex.exe");
            if !candidate.is_file() {
                continue;
            }
            let version = parse_version_from_dir_name(&name);
            let better = match &best {
                None => true,
                Some((best_version, _)) => version > *best_version,
            };
            if better {
                best = Some((version, candidate));
            }
        }
    }
    best.map(|(_, path)| path)
        .or_else(|| detect_macos_codex_app_path_in(roots))
}

fn detect_macos_codex_app_path_in(roots: &[PathBuf]) -> Option<PathBuf> {
    for root in roots {
        for bundle_name in MACOS_CODEX_APP_BUNDLE_NAMES {
            let macos_dir = root.join(bundle_name).join("Contents").join("MacOS");
            // 不写死主程序名：直接取 Contents/MacOS 里的主可执行文件。改名过渡期外壳名
            // （Codex.app）和里面的主程序名（ChatGPT）可能对不上，死绑配对会整个漏掉。
            if let Some(exe) = first_macos_bundle_executable(&macos_dir) {
                return Some(exe);
            }
        }
    }
    None
}

/// 取 `.app/Contents/MacOS` 里的主可执行文件。macOS 规范里这个目录通常只放一个主程序；
/// 有多个时按文件名排序取第一个（确定、可测）。纯按文件是否存在判断，不依赖具体命名，
/// 因此 `Codex.app` 配 `ChatGPT`、`ChatGPT.app` 配 `Codex` 等任意组合都能认到。
fn first_macos_bundle_executable(macos_dir: &Path) -> Option<PathBuf> {
    let mut executables: Vec<PathBuf> = std::fs::read_dir(macos_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    executables.sort();
    executables.into_iter().next()
}

/// 从包目录名里抽第一段点分数字版本
/// （如 `openai.codex_26.608.1337.0_x64__hash` → `[26, 608, 1337, 0]`）。
fn parse_version_from_dir_name(name: &str) -> Vec<u64> {
    for token in name.split(|c| c == '_' || c == ' ') {
        let nums: Vec<u64> = token
            .split('.')
            .filter_map(|part| part.parse::<u64>().ok())
            .collect();
        if nums.len() >= 2 {
            return nums;
        }
    }
    Vec::new()
}

// *Codex* 也会命中 OpenAI.CodexPrimaryRuntime，且运行库可能排在首位或版本更高。
// 路径和启动入口都必须只查询桌面包。
#[cfg(target_os = "windows")]
const CODEX_APPX_QUERY: &str = "Get-AppxPackage -Name 'OpenAI.Codex' -ErrorAction SilentlyContinue | Sort-Object -Property Version -Descending";

#[cfg(target_os = "windows")]
fn detect_codex_via_appx() -> Option<PathBuf> {
    let output = run_powershell_expect_success(&format!(
        "{CODEX_APPX_QUERY} | Select-Object -ExpandProperty InstallLocation"
    ))
    .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|location| !location.is_empty())
        .map(|location| Path::new(location).join("app").join("Codex.exe"))
        .find(|exe| exe.is_file())
}

/// 探测 Codex 桌面应用可执行文件。
/// Windows：先 Appx 再扫盘；macOS：`/Applications/Codex.app` 或 `ChatGPT.app`；其它：None。
fn probe_codex_app_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if let Some(path) = detect_codex_via_appx() {
            return Some(path);
        }
        let mut roots = Vec::new();
        for drive in b'A'..=b'Z' {
            let drive = drive as char;
            let root = if drive == 'C' {
                format!(r"{drive}:\Program Files\WindowsApps")
            } else {
                format!(r"{drive}:\WindowsApps")
            };
            let path = PathBuf::from(root);
            if path.exists() {
                roots.push(path);
            }
        }
        return detect_codex_app_path_in(&roots);
    }
    #[cfg(target_os = "macos")]
    {
        return detect_macos_codex_app_path_in(&[
            PathBuf::from("/Applications"),
            quotio_platform::expand_home_path("~/Applications"),
        ]);
    }
    #[allow(unreachable_code)]
    None
}

/// 高频状态刷新复用仍有效的路径。商店更新移除旧文件后立即重查，失败只短暂缓存。
#[derive(Default)]
struct CodexAppCache {
    path: Option<PathBuf>,
    missed_at: Option<std::time::Instant>,
}

impl CodexAppCache {
    fn resolve(&mut self, force: bool, probe: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
        if !force {
            if let Some(path) = self.path.as_ref().filter(|path| path.is_file()) {
                return Some(path.clone());
            }
            if self.missed_at.is_some_and(|at| at.elapsed().as_secs() < 60) {
                return None;
            }
        }
        self.path = probe();
        self.missed_at = self.path.is_none().then(std::time::Instant::now);
        self.path.clone()
    }
}

fn resolve_cached_app_path(force: bool) -> Option<PathBuf> {
    static CACHE: std::sync::Mutex<CodexAppCache> = std::sync::Mutex::new(CodexAppCache {
        path: None,
        missed_at: None,
    });
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .resolve(force, probe_codex_app_path)
}

/// 手动探测和启动时绕过缓存，并更新后续状态刷新使用的路径。
pub fn detect_codex_app_path() -> Option<PathBuf> {
    resolve_cached_app_path(true)
}

pub fn detect_codex_app_path_cached() -> Option<PathBuf> {
    resolve_cached_app_path(false)
}

// ---------- 从代理拉取真实模型 ----------

pub(crate) fn proxy_base(endpoint: &str) -> String {
    let base = endpoint.trim().trim_end_matches('/');
    if base.ends_with("/v1") {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

/// 模型列表和启动共用同一地址和密钥。只允许在原端点复用本机默认密钥。
pub(crate) fn proxy_target(
    local: &str,
    endpoint: &str,
    key: &str,
    default_key: impl FnOnce() -> String,
) -> Result<(String, String), String> {
    let endpoint = if endpoint.trim().is_empty() {
        local
    } else {
        endpoint.trim()
    };
    let url = url::Url::parse(&proxy_base(endpoint)).map_err(|_| "invalid_url")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("invalid_url".into());
    }
    let key = if !key.trim().is_empty() {
        key.trim().to_owned()
    } else if url::Url::parse(&proxy_base(local)).as_ref() == Ok(&url) {
        default_key()
    } else {
        String::new()
    };
    Ok((endpoint.to_owned(), key))
}

/// 只读模型列表，不转发重定向，不把含密钥或地址的原始错误传回界面。
pub fn fetch_proxy_codex_models(endpoint: &str, api_key: &str) -> Result<Vec<String>, String> {
    fetch_proxy_models(endpoint, api_key, std::time::Duration::from_secs(10))
}

fn fetch_proxy_models(
    endpoint: &str,
    api_key: &str,
    timeout: std::time::Duration,
) -> Result<Vec<String>, String> {
    let url = format!("{}/models", proxy_base(endpoint));
    let agent = ureq::builder()
        .redirects(0)
        .timeout(timeout)
        .timeout_connect(std::time::Duration::from_secs(4))
        .timeout_read(std::time::Duration::from_secs(6))
        .build();
    let mut request = agent.get(&url).set("Accept", "application/json");
    if !api_key.is_empty() {
        request = request.set("Authorization", &format!("Bearer {api_key}"));
    }
    let response = request.call().map_err(|error| match error {
        ureq::Error::Status(401 | 403, _) => "unauthorized",
        _ => "unavailable",
    })?;
    if response.status() != 200 {
        return Err("unavailable".into());
    }
    let json: Value = response.into_json().map_err(|_| "invalid_response")?;
    let models = json
        .get("data")
        .and_then(Value::as_array)
        .ok_or("invalid_response")?;
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<String> = models
        .iter()
        .filter_map(|model| model.get("id")?.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty() && !id.chars().any(char::is_control) && seen.insert(*id))
        .map(str::to_owned)
        .collect();
    if !models.is_empty() && ids.is_empty() {
        return Err("invalid_response".into());
    }
    Ok(ids)
}

/// Only enforce the model list of our own loopback CPA. Custom gateways may
/// accept manual aliases without exposing /models. Never probe those on launch.
pub(crate) fn check_local_model(
    local: &str,
    endpoint: &str,
    key: &str,
    model: &str,
) -> Result<(), String> {
    use std::time::Duration;
    let model = model.trim();
    if model.is_empty() {
        return Ok(());
    }
    let url = url::Url::parse(&proxy_base(endpoint)).map_err(|_| "请检查代理地址")?;
    if url::Url::parse(&proxy_base(local)).as_ref() != Ok(&url)
        || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        return Ok(());
    }

    // A newly started CPA can listen before its account registry is ready.
    // Keep the bounded retry local and read-only; no /responses or fallback model.
    let fetch = || fetch_proxy_models(endpoint, key, Duration::from_millis(750));
    let mut result = fetch();
    for _ in 0..2 {
        match &result {
            Ok(ids) if ids.iter().any(|id| id == model) => return Ok(()),
            Err(e) if e == "unauthorized" => break,
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(300));
        result = fetch();
    }
    match result {
        Ok(ids) if ids.iter().any(|id| id == model) => Ok(()),
        Ok(ids) if ids.is_empty() => {
            Err("本机 CPA 没有可用模型，请检查代理账号池和密钥后刷新模型列表。".into())
        }
        Ok(_) => Err(format!(
            "本机 CPA 未列出模型「{model}」。请检查核心版本和账号池权限，在启动方案中刷新模型列表后重试。"
        )),
        Err(e) if e == "unauthorized" => {
            Err("本机 CPA 拒绝访问模型列表，请检查启动方案的 API 密钥。".into())
        }
        Err(_) => Err("无法读取本机 CPA 模型列表，请检查代理是否正常运行后重试。".into()),
    }
}

// ---------- 账号列表 + 绑定注入 ----------

/// 一个可绑定的 Codex 账号（来自 `~/.cli-proxy-api` 的 codex auth 文件）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct CodexAccountRef {
    /// 文件名去掉 `.json`，作为稳定 key。
    pub key: String,
    pub email: String,
    pub disabled: bool,
}

pub(crate) fn is_codex_auth(file_name: &str, value: &Value) -> bool {
    let name = file_name.to_lowercase();
    let type_codex = value.get("type").and_then(|v| v.as_str()) == Some("codex");
    let has_tokens = value.get("access_token").is_some()
        && value.get("id_token").is_some()
        && value.get("refresh_token").is_some();
    (name.contains("codex") || type_codex) && has_tokens
}

/// 列出可绑定的 Codex 账号（供前端下拉）。
pub fn list_codex_accounts() -> Vec<CodexAccountRef> {
    let dir = proxy_auth_dir();
    let mut accounts = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return accounts;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_string();
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if !is_codex_auth(&file_name, &value) {
            continue;
        }
        let key = file_name.trim_end_matches(".json").to_string();
        let email = value
            .get("email")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let disabled = value
            .get("disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        accounts.push(CodexAccountRef {
            key,
            email,
            disabled,
        });
    }
    accounts.sort_by(|a, b| a.email.cmp(&b.email));
    accounts
}

/// 把 cli-proxy 的 codex auth（扁平）转成 Codex 官方 auth.json（嵌套）。纯函数，便于测试。
pub fn build_codex_auth_json(src: &Value) -> Value {
    let get = |key: &str| {
        src.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": Value::Null,
        "tokens": {
            "id_token": get("id_token"),
            "access_token": get("access_token"),
            "refresh_token": get("refresh_token"),
            "account_id": get("account_id"),
        },
        "last_refresh": src.get("last_refresh").cloned().unwrap_or(Value::Null),
    })
}

/// 读取某个绑定账号的源文件。
fn read_proxy_codex_account(key: &str) -> Result<Value, String> {
    let path = proxy_auth_dir().join(format!("{key}.json"));
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取账号文件失败 {}: {e}", path.display()))?;
    serde_json::from_str::<Value>(&text).map_err(|e| format!("解析账号文件失败: {e}"))
}

pub(crate) fn read_proxy_account_from(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读取账号文件失败 {}: {e}", path.display()))?;
    serde_json::from_str::<Value>(&text).map_err(|e| format!("解析账号文件失败: {e}"))
}

pub(crate) fn write_proxy_account_to(path: &Path, value: &Value) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(value).map_err(|e| format!("序列化账号文件失败: {e}"))?;
    // 原子写(临时文件 → rename + 0600):账号文件含长期凭据,且 CLIProxyAPI 跨进程
    // 同时读;原地 fs::write 截断会有半写窗口,坏了要重登。atomic_write 让读者只会看到
    // 完整的旧文件或完整的新文件,绝不读到半截;写失败也是整体失败、不损坏原文件。
    quotio_platform::atomic_write(path, text.as_bytes(), true)
        .map_err(|e| format!("写入账号文件失败 {}: {e}", path.display()))
}

/// 切换 Codex 绑定账号：释放旧绑定账号，锁定新绑定账号。
/// 锁定方式是写入 `disabled=true`，让 CLIProxyAPI 不把它放进反代池。
pub fn apply_bound_account_selection(previous_key: &str, next_key: &str) -> Result<(), String> {
    crate::with_agent_config_io_lock(|| {
        apply_bound_account_selection_in(&proxy_auth_dir(), previous_key, next_key)
    })
}

fn apply_bound_account_selection_in(
    dir: &Path,
    previous_key: &str,
    next_key: &str,
) -> Result<(), String> {
    let previous_key = previous_key.trim();
    let next_key = next_key.trim();

    if !previous_key.is_empty() && previous_key != next_key {
        release_bound_account_login_only_in(dir, previous_key)?;
    }
    if !next_key.is_empty() {
        mark_bound_account_login_only_in(dir, next_key)?;
    }
    Ok(())
}

/// 把账号标记为“仅用于 Codex 登录”，并保留它原来的 disabled 状态，供切号时恢复。
pub fn mark_bound_account_login_only(key: &str) -> Result<(), String> {
    crate::with_agent_config_io_lock(|| mark_bound_account_login_only_unlocked(key))
}

pub(crate) fn mark_bound_account_login_only_unlocked(key: &str) -> Result<(), String> {
    mark_bound_account_login_only_in(&proxy_auth_dir(), key)
}

fn mark_bound_account_login_only_in(dir: &Path, key: &str) -> Result<(), String> {
    let path = proxy_account_path_in(dir, key.trim());
    let mut value = read_proxy_account_from(&path)?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| format!("账号文件不是 JSON 对象: {}", path.display()))?;
    let was_already_bound = object
        .get(BOUND_LOGIN_ONLY_FIELD)
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let previous_disabled = if was_already_bound {
        object
            .get(PREVIOUS_DISABLED_FIELD)
            .and_then(|value| value.as_bool())
            .unwrap_or_else(|| {
                object
                    .get("disabled")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
            })
    } else {
        object
            .get("disabled")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    };
    object.insert("disabled".to_string(), Value::Bool(true));
    object.insert(BOUND_LOGIN_ONLY_FIELD.to_string(), Value::Bool(true));
    object.insert(
        PREVIOUS_DISABLED_FIELD.to_string(),
        Value::Bool(previous_disabled),
    );
    write_proxy_account_to(&path, &value)
}

/// 释放由 Quotio 绑定逻辑禁用的账号，恢复为绑定前的 disabled 状态。
pub fn release_bound_account_login_only(key: &str) -> Result<(), String> {
    crate::with_agent_config_io_lock(|| release_bound_account_login_only_unlocked(key))
}

pub(crate) fn release_bound_account_login_only_unlocked(key: &str) -> Result<(), String> {
    release_bound_account_login_only_in(&proxy_auth_dir(), key)
}

fn release_bound_account_login_only_in(dir: &Path, key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Ok(());
    }
    let path = proxy_account_path_in(dir, key);
    if !path.exists() {
        return Ok(());
    }
    release_bound_account_login_only_at(&path).map(|_| ())
}

fn release_bound_account_login_only_at(path: &Path) -> Result<bool, String> {
    let mut value = read_proxy_account_from(path)?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| format!("账号文件不是 JSON 对象: {}", path.display()))?;
    let is_bound_login_only = object
        .get(BOUND_LOGIN_ONLY_FIELD)
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if !is_bound_login_only {
        return Ok(false);
    }
    let previous_disabled = object
        .get(PREVIOUS_DISABLED_FIELD)
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    object.insert("disabled".to_string(), Value::Bool(previous_disabled));
    object.remove(BOUND_LOGIN_ONLY_FIELD);
    object.remove(PREVIOUS_DISABLED_FIELD);
    write_proxy_account_to(path, &value)?;
    Ok(true)
}

pub(crate) fn reconcile_login_only_markers_unlocked(
    retain_key: Option<&str>,
) -> Result<usize, String> {
    reconcile_login_only_markers_in(&proxy_auth_dir(), retain_key)
}

fn reconcile_login_only_markers_in(dir: &Path, retain_key: Option<&str>) -> Result<usize, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(format!(
                "读取 CLIProxyAPI 账号目录失败 {}: {error}",
                dir.display()
            ));
        }
    };
    let retain_key = retain_key.map(str::trim).filter(|key| !key.is_empty());
    let mut released = 0;
    let mut errors = Vec::new();

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!(
                    "遍历 CLIProxyAPI 账号目录失败 {}: {error}",
                    dir.display()
                ));
                continue;
            }
        };
        let path = entry.path();
        let is_json = path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }

        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                errors.push(format!("读取账号文件失败 {}: {error}", path.display()));
                continue;
            }
        };
        if !text.contains(BOUND_LOGIN_ONLY_FIELD) {
            continue;
        }
        let value = match serde_json::from_str::<Value>(&text) {
            Ok(value) => value,
            Err(error) => {
                errors.push(format!("解析账号文件失败 {}: {error}", path.display()));
                continue;
            }
        };
        let is_bound_login_only = value
            .get(BOUND_LOGIN_ONLY_FIELD)
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !is_bound_login_only {
            continue;
        }
        let Some(key) = path.file_stem().and_then(OsStr::to_str) else {
            errors.push(format!("账号文件名无法识别: {}", path.display()));
            continue;
        };
        if retain_key.is_some_and(|retain_key| key.eq_ignore_ascii_case(retain_key)) {
            continue;
        }

        match release_bound_account_login_only_at(&path) {
            Ok(true) => released += 1,
            Ok(false) => {}
            Err(error) => errors.push(error),
        }
    }

    if errors.is_empty() {
        Ok(released)
    } else {
        Err(format!(
            "清理 Codex 登录专用账号标记失败:\n{}",
            errors.join("\n")
        ))
    }
}

/// 绑定账号：把选中号的凭证写进 `~/.codex/auth.json`。
pub fn inject_bound_account(key: &str) -> Result<(), String> {
    crate::with_agent_config_io_lock(|| inject_bound_account_unlocked(key))
}

pub(crate) fn inject_bound_account_unlocked(key: &str) -> Result<(), String> {
    let src = read_proxy_codex_account(key)?;
    let auth = build_codex_auth_json(&src);
    let home = codex_home();
    std::fs::create_dir_all(&home).map_err(|e| format!("创建 ~/.codex 失败: {e}"))?;
    let auth_path = codex_auth_path();
    let text =
        serde_json::to_string_pretty(&auth).map_err(|e| format!("序列化 auth.json 失败: {e}"))?;
    std::fs::write(&auth_path, text).map_err(|e| format!("写入 auth.json 失败: {e}"))?;
    // ~/.codex/auth.json 含注入账号的 token:Unix 上收紧到 0600(Windows no-op)。
    let _ = quotio_platform::set_sensitive_permissions(&auth_path);
    Ok(())
}

// ---------- 启动生命周期：备份 / 还原 / 杀进程 ----------

#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CodexLaunchPhase {
    #[default]
    Prepared,
    Running,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct CodexLaunchSessionState {
    pub profile_id: String,
    /// None 表示登录由 Codex 自行管理，启动和恢复都不操作 auth.json。
    pub account_key: Option<String>,
    pub launch_mode: String,
    pub pid: Option<u32>,
    #[serde(default)]
    pub phase: CodexLaunchPhase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaunchBackupStatus {
    Missing,
    Legacy,
    Managed(CodexLaunchSessionState),
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CodexLaunchBackup {
    /// 只在接管登录时备份；此时 None 表示启动前文件不存在。
    auth_json: Option<String>,
    /// 启动前 `~/.codex/config.toml` 内容（None = 当时不存在）。
    config_toml: Option<String>,
    /// Quotio 管理的启动会话元数据；旧备份没有此字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<CodexLaunchSessionState>,
}

/// 一次「启动」的会话：记录启动的进程 pid，用于「停止」或关闭软件时杀进程。
/// 文件恢复通过 `~/.codex/quotio-launch-backup.json` 完成。
pub struct CodexSession {
    pub pid: Option<u32>,
    pub launch_mode: String,
    /// 是否由跨重启的 Running metadata 恢复；恢复态允许在从未探测到进程时去抖结束。
    pub recovered: bool,
    /// 监控：是否已观测到 Codex 进程在跑（启动初期进程可能还没出现，避免误判退出）。
    pub seen_running: bool,
    /// 监控：连续未观测到进程的次数（去抖：tasklist 偶发失败不算退出）。
    pub miss_count: u8,
    /// 会话创建时间（启动宽限期判断用）。
    pub started_at: std::time::Instant,
}

impl CodexSession {
    pub fn new(pid: Option<u32>, launch_mode: &str) -> Self {
        Self {
            pid,
            launch_mode: launch_mode.to_string(),
            recovered: false,
            seen_running: false,
            miss_count: 0,
            started_at: std::time::Instant::now(),
        }
    }

    pub(crate) fn recovered(launch_mode: &str) -> Self {
        Self {
            pid: None,
            launch_mode: launch_mode.to_string(),
            recovered: true,
            seen_running: false,
            miss_count: 0,
            started_at: std::time::Instant::now(),
        }
    }
}

/// Codex 桌面应用进程是否在运行（按进程名，best-effort；查不到命令时按「在跑」算，避免误还原）。
pub fn codex_app_process_running() -> bool {
    #[cfg(target_os = "windows")]
    {
        // 商店版 Codex 的进程名可能是 Codex 或 ChatGPT(见 close_codex_app 注释),两者都探。
        for pat in ["codex*", "ChatGPT*"] {
            let Ok(output) = quiet_command("tasklist")
                .args(["/FI", &format!("IMAGENAME eq {pat}"), "/NH"])
                .output()
            else {
                return true;
            };
            let text = String::from_utf8_lossy(&output.stdout).to_lowercase();
            if text.contains("codex") || text.contains("chatgpt") {
                return true;
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        for bundle_name in MACOS_CODEX_APP_BUNDLE_NAMES {
            let Ok(output) = Command::new("pgrep").args(["-f", bundle_name]).output() else {
                return true;
            };
            if output.status.success() {
                return true;
            }
        }
        false
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        true
    }
}

/// 指定 pid 的进程是否存活（best-effort；查不到命令时按存活算，避免误还原）。
pub fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "windows")]
    {
        let Ok(output) = quiet_command("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
        else {
            return true;
        };
        // 命中时输出 CSV 行（含引号包着的 pid 列）；无命中时是一行 INFO 提示。
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(true)
    }
}

/// 读当前 auth.json + config.toml 内容（None = 文件不存在），用于启动前备份。
pub fn read_codex_state() -> (Option<String>, Option<String>) {
    read_codex_state_in(&codex_home())
}

fn read_codex_state_in(home: &Path) -> (Option<String>, Option<String>) {
    (
        std::fs::read_to_string(home.join("auth.json")).ok(),
        std::fs::read_to_string(home.join("config.toml")).ok(),
    )
}

/// 把启动前的 auth.json + config.toml 状态写进一个固定备份文件。
pub fn write_launch_backup() -> Result<(), String> {
    crate::with_agent_config_io_lock(write_launch_backup_unlocked)
}

pub(crate) fn write_launch_backup_unlocked() -> Result<(), String> {
    write_launch_backup_in(&codex_home(), None)
}

pub(crate) fn write_launch_backup_for_session_unlocked(
    session: CodexLaunchSessionState,
) -> Result<(), String> {
    write_launch_backup_in(&codex_home(), Some(session))
}

// 旧备份没有 session，也需要恢复登录。恢复时只看启动时记录的模式，
// 即使方案被编辑或删除，也不能覆盖 Codex 运行期间自行刷新的登录凭证。
fn manages_auth(session: Option<&CodexLaunchSessionState>) -> bool {
    session.is_none_or(|state| state.account_key.is_some())
}

fn read_launch_file(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("无法备份 {}: {e}", path.display())),
    }
}

fn write_launch_backup_in(
    home: &Path,
    session: Option<CodexLaunchSessionState>,
) -> Result<(), String> {
    std::fs::create_dir_all(home).map_err(|e| format!("创建 ~/.codex 失败: {e}"))?;
    let backup_path = home.join(LAUNCH_BACKUP_FILE);
    if backup_path.exists() {
        return Err(format!("Codex 启动备份已存在: {}", backup_path.display()));
    }
    let backup = CodexLaunchBackup {
        auth_json: if manages_auth(session.as_ref()) {
            read_launch_file(&home.join("auth.json"))?
        } else {
            None
        },
        config_toml: read_launch_file(&home.join("config.toml"))?,
        session,
    };
    let text = serde_json::to_string_pretty(&backup)
        .map_err(|e| format!("序列化 Codex 启动备份失败: {e}"))?;
    quotio_platform::atomic_write(&backup_path, text.as_bytes(), true)
        .map_err(|e| format!("写入 Codex 启动备份失败: {e}"))
}

pub(crate) fn load_launch_backup_status_unlocked() -> Result<LaunchBackupStatus, String> {
    load_launch_backup_status_in(&codex_home())
}

fn load_launch_backup_status_in(home: &Path) -> Result<LaunchBackupStatus, String> {
    let backup_path = home.join(LAUNCH_BACKUP_FILE);
    let text = match std::fs::read_to_string(&backup_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LaunchBackupStatus::Missing);
        }
        Err(error) => {
            return Err(format!(
                "读取 Codex 启动备份失败 {}: {error}",
                backup_path.display()
            ));
        }
    };
    let backup: CodexLaunchBackup =
        serde_json::from_str(&text).map_err(|e| format!("解析 Codex 启动备份失败: {e}"))?;
    Ok(match backup.session {
        Some(session) => LaunchBackupStatus::Managed(session),
        None => LaunchBackupStatus::Legacy,
    })
}

pub(crate) fn mark_launch_session_running_unlocked(pid: Option<u32>) -> Result<(), String> {
    mark_launch_session_running_in(&codex_home(), pid)
}

fn mark_launch_session_running_in(home: &Path, pid: Option<u32>) -> Result<(), String> {
    let backup_path = home.join(LAUNCH_BACKUP_FILE);
    let text = std::fs::read_to_string(&backup_path)
        .map_err(|e| format!("读取 Codex 启动备份失败 {}: {e}", backup_path.display()))?;
    let mut backup: CodexLaunchBackup =
        serde_json::from_str(&text).map_err(|e| format!("解析 Codex 启动备份失败: {e}"))?;
    let session = backup
        .session
        .as_mut()
        .ok_or_else(|| "Codex 启动备份缺少会话元数据，无法标记运行状态".to_string())?;
    session.phase = CodexLaunchPhase::Running;
    session.pid = pid;
    let text = serde_json::to_string_pretty(&backup)
        .map_err(|e| format!("序列化 Codex 启动备份失败: {e}"))?;
    quotio_platform::atomic_write(&backup_path, text.as_bytes(), true)
        .map_err(|e| format!("更新 Codex 启动会话失败 {}: {e}", backup_path.display()))
}

pub fn launch_backup_exists() -> bool {
    codex_launch_backup_path().exists()
}

/// 仅恢复启动时由 Quotio 接管的文件，恢复成功后删除备份文件。
pub fn restore_codex_state_from_launch_backup() -> Result<(), String> {
    crate::with_agent_config_io_lock(restore_codex_state_from_launch_backup_unlocked)
}

pub(crate) fn restore_codex_state_from_launch_backup_unlocked() -> Result<(), String> {
    restore_codex_state_from_launch_backup_in(&codex_home())
}

fn restore_codex_state_from_launch_backup_in(home: &Path) -> Result<(), String> {
    let backup_path = home.join(LAUNCH_BACKUP_FILE);
    let text = std::fs::read_to_string(&backup_path)
        .map_err(|e| format!("读取 Codex 启动备份失败 {}: {e}", backup_path.display()))?;
    let backup: CodexLaunchBackup =
        serde_json::from_str(&text).map_err(|e| format!("解析 Codex 启动备份失败: {e}"))?;
    if manages_auth(backup.session.as_ref()) {
        restore_one(&home.join("auth.json"), &backup.auth_json)?;
    }
    restore_one(&home.join("config.toml"), &backup.config_toml)?;
    // Restoring config.toml flips Codex's model_provider back (cliproxyapi →
    // openai). Codex hides history whose provider != the current config's, so
    // re-align the session metadata to the restored provider — otherwise the
    // sessions from the proxy run vanish after stopping. Best-effort, no backup.
    let _ = crate::codex_session_visibility::repair_session_visibility_in_dir_unlocked(home, false);
    std::fs::remove_file(&backup_path)
        .map_err(|e| format!("删除 Codex 启动备份失败 {}: {e}", backup_path.display()))?;
    Ok(())
}

pub(crate) fn cleanup_managed_codex_disk_state_unlocked() -> Result<usize, String> {
    cleanup_managed_codex_disk_state_in(&codex_home(), &proxy_auth_dir())
}

fn cleanup_managed_codex_disk_state_in(home: &Path, auth_dir: &Path) -> Result<usize, String> {
    let reconciliation = reconcile_login_only_markers_in(auth_dir, None);
    let backup_path = home.join(LAUNCH_BACKUP_FILE);
    let restore = match backup_path.try_exists() {
        Ok(true) => restore_codex_state_from_launch_backup_in(home),
        Ok(false) => Ok(()),
        Err(error) => Err(format!(
            "检查 Codex 启动备份失败 {}: {error}",
            backup_path.display()
        )),
    };

    match (reconciliation, restore) {
        (Ok(released), Ok(())) => Ok(released),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(reconciliation_error), Err(restore_error)) => Err(format!(
            "{reconciliation_error}\n恢复 Codex 启动备份失败: {restore_error}"
        )),
    }
}

/// 把 auth.json + config.toml 还原到备份内容（None = 原本不存在 → 删除）。
pub fn restore_codex_state(auth: &Option<String>, config: &Option<String>) -> Result<(), String> {
    crate::with_agent_config_io_lock(|| {
        restore_one(&codex_auth_path(), auth)?;
        restore_one(&codex_config_path(), config)?;
        Ok(())
    })
}

fn restore_one(path: &Path, backup: &Option<String>) -> Result<(), String> {
    match backup {
        Some(content) => {
            std::fs::write(path, content).map_err(|e| format!("还原 {} 失败: {e}", path.display()))
        }
        None => {
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
            Ok(())
        }
    }
}

/// 杀掉进程（Windows 用 taskkill /T 连子进程一起）。best-effort。
pub fn kill_process(pid: u32) {
    #[cfg(target_os = "windows")]
    {
        let _ = quiet_command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
    }
}

/// 关掉所有 Codex 进程（best-effort，不弹窗）：
///   - 桌面应用 `Codex.exe` + CLI 原生二进制（可能叫 `codex.exe`，或带平台后缀 `codex-*.exe`）
///     —— 统一按 `codex*` 进程名匹配，一并收掉；
///   - node 起的 codex CLI（进程名是 `node.exe`、命令行里含 codex）—— 按命令行兜底。
///
/// 之前只按 `Codex.exe` 杀：用「终端」方案起的 codex（原生二进制名带后缀 / node 起的）根本杀不掉，
/// 且终端是用 `wt` 开的、记下的 pid 是个转瞬即逝的启动器并不可靠；于是停止/切方案后旧 codex 还活着、
/// 还拿着启动时读进内存的旧配置（旧 key）在发请求（用户实测：停了卫龙、起了 codex，日志里还在请求
/// 卫龙、会话卡思考）。停止 / 切换 / 启动自愈都走这里，所以一处修好就全修好。
pub fn close_codex_app() {
    #[cfg(target_os = "windows")]
    {
        // `codex*` 覆盖桌面应用 `Codex.exe` + 原生 CLI `codex*.exe`（含平台后缀）；`ChatGPT.exe`
        // 覆盖商店版 Codex —— OpenAI 把商店应用的进程名叫 `ChatGPT`（与 macOS 上 `Codex.app` 里
        // 主程序叫 `ChatGPT` 是同源的交叉命名）。只按 `codex*` 匹配根本杀不掉商店版,旧实例会残留
        // 累积、单实例激活失败导致「启动不起来」。/T 连子进程一起杀。
        for pat in ["codex*", "ChatGPT.exe"] {
            let _ = quiet_command("taskkill")
                .args(["/F", "/T", "/FI", &format!("IMAGENAME eq {pat}")])
                .output();
        }
        // 兜底：node 起的 codex CLI（按进程名抓不到，按命令行含 codex 抓）。
        let _ = run_powershell(
            "Get-CimInstance Win32_Process -Filter \"Name='node.exe'\" | Where-Object { $_.CommandLine -like '*codex*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }",
        );
    }
    #[cfg(target_os = "macos")]
    {
        for bundle_name in MACOS_CODEX_APP_BUNDLE_NAMES {
            let _ = Command::new("pkill").args(["-f", bundle_name]).output();
        }
        let _ = Command::new("pkill").args(["-x", "codex"]).output();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = Command::new("pkill").args(["-x", "codex"]).output();
    }
}

// ---------- 启动 ----------

/// App 模式：直接 spawn `Codex.exe`，独立于 Quotio 进程。返回 pid。
///
/// 商店版（MSIX）Codex 装在 `WindowsApps` 下，普通进程直接 CreateProcess 会被
/// ACL 拒绝（os error 5），此时回退到 shell 启动（PowerShell `Start-Process` →
/// `shell:AppsFolder` 应用入口激活）；shell 启动拿不到子进程句柄，
/// 启动后按进程名探测 pid（启动前已 `close_codex_app`，找到的就是新实例），
/// 探测不到则返回 None（停止时仍有按名 taskkill 兜底）。
pub fn launch_codex_app(exe: &Path) -> Result<Option<u32>, String> {
    if !exe.exists() {
        return Err(format!("Codex 应用不存在: {}", exe.display()));
    }
    // 商店版（WindowsApps/MSIX）：直接 spawn / CreateProcess 这个 exe 会拉起一个**不完整
    // 的实例**——在部分系统（实测 Windows LTSC 精简版）上起来一下就自退，Codex 根本用不成；
    // 有时 spawn 甚至「假成功」返回一个转瞬即逝的 pid。MSIX 必须用
    // `shell:AppsFolder\<AppUserModelId>` 激活（见 launch_codex_app_via_shell）。所以
    // WindowsApps 路径一律走 shell 激活、不再尝试直接 spawn。shell 激活拿不到子进程句柄，
    // 启动后 best-effort 轻探最多 1.5 秒按进程名取 pid（只作停止时精确杀进程的额外保险）。
    #[cfg(target_os = "windows")]
    {
        if is_windowsapps_path(exe) {
            launch_codex_app_via_shell(exe)?;
            return Ok(resolve_codex_app_pid_within(
                std::time::Duration::from_millis(1500),
            ));
        }
    }
    // 非商店（绿色版 / 直接 exe / CLI 二进制）：独立于 Quotio 进程直接 spawn。
    let mut command = Command::new(exe);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    match command.spawn() {
        Ok(child) => Ok(Some(child.id())),
        Err(err) => Err(format!("启动 Codex 应用失败: {err}")),
    }
}

/// 路径是否在 WindowsApps（商店应用安装目录）下。
#[cfg(target_os = "windows")]
pub(crate) fn is_windowsapps_path(path: &Path) -> bool {
    path.to_string_lossy()
        .to_lowercase()
        .contains("\\windowsapps\\")
}

/// PowerShell 单引号字符串转义（`'` → `''`）。
#[cfg(target_os = "windows")]
fn escape_powershell_single_quoted(value: &str) -> String {
    value.replace('\'', "''")
}

#[cfg(target_os = "windows")]
fn run_powershell_with_program(script: &str) -> Result<(PathBuf, std::process::Output), String> {
    try_powershell_candidates(&windows_powershell_candidates(), |program| {
        quiet_command(program)
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
    })
}

#[cfg(target_os = "windows")]
fn run_powershell(script: &str) -> Result<std::process::Output, String> {
    run_powershell_with_program(script).map(|(_, output)| output)
}

#[cfg(target_os = "windows")]
fn resolve_powershell_program() -> Result<PathBuf, String> {
    run_powershell_with_program("$null").map(|(program, _)| program)
}

#[cfg(target_os = "windows")]
fn run_powershell_expect_success(script: &str) -> Result<std::process::Output, String> {
    let output = run_powershell(script)?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_head: String = stderr.trim().chars().take(300).collect();
    Err(if stderr_head.is_empty() {
        format!("PowerShell 退出码 {}", output.status)
    } else {
        stderr_head
    })
}

/// WindowsApps 直接 spawn 被拒后的 shell 启动：**优先**用 `shell:AppsFolder\<AppUserModelId>`
/// 激活商店应用，探测不到入口或激活失败时才退回直接 `Start-Process` exe 路径。
///
/// 为什么 AppsFolder 优先：`shell:AppsFolder` 是把 MSIX 商店应用**完整拉起**的正规方式。
/// 之前先试「exe 路径 Start-Process」，在某些系统（实测 **Windows LTSC 精简版**）上会
/// 「假成功」——`Start-Process` 不报错、进程也起来一下，但按 exe 路径拉起的 MSIX 实例
/// 不完整、随即自退；又因为返回成功就 `return`、不再走 AppsFolder，于是 Codex 永远起不来
/// （用户实测：手动 `Start-Process shell:AppsFolder\OpenAI.Codex_…!App` 能干净启动，
/// 而 Quotio 一键启动只闪一下）。故把顺序倒过来。
#[cfg(target_os = "windows")]
fn launch_codex_app_via_shell(exe: &Path) -> Result<(), String> {
    let exe_script = || {
        format!(
            "Start-Process -FilePath '{}' -ErrorAction Stop | Out-Null",
            escape_powershell_single_quoted(&exe.to_string_lossy())
        )
    };
    if let Some(app_id) = detect_codex_store_app_id() {
        let script = format!(
            "Start-Process -FilePath ('shell:AppsFolder\\' + '{}') -ErrorAction Stop | Out-Null",
            escape_powershell_single_quoted(&app_id)
        );
        match run_powershell_expect_success(&script) {
            Ok(_) => return Ok(()),
            Err(store_error) => {
                // 商店入口激活失败：兜底试直接 exe 路径（绿色版 / 非 MSIX 就靠这个）。
                return run_powershell_expect_success(&exe_script())
                    .map(|_| ())
                    .map_err(|exe_error| {
                        format!(
                            "启动 Codex 应用失败（商店入口 {app_id}: {store_error}；exe 路径: {exe_error}）"
                        )
                    });
            }
        }
    }
    // 没探测到商店入口（非 MSIX / 绿色版）：直接 exe 路径。
    run_powershell_expect_success(&exe_script())
        .map(|_| ())
        .map_err(|error| format!("启动 Codex 应用失败: {error}"))
}

/// 探测商店版 Codex 的 AppUserModelId（`<PackageFamilyName>!<AppId>`）：
/// 先 `Get-StartApps`（开始菜单注册的真实入口），拿不到再用 Appx 包名拼 `!App`。
#[cfg(target_os = "windows")]
fn detect_codex_store_app_id() -> Option<String> {
    let stdout_first_line = |output: std::process::Output| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_string)
    };
    if let Some(app_id) = run_powershell(
        "$entry = Get-StartApps | Where-Object { $_.AppID -like 'OpenAI.Codex_*' } | Select-Object -First 1; if ($entry) { [string]$entry.AppID }",
    )
    .ok()
    .and_then(stdout_first_line)
    {
        return Some(app_id);
    }
    run_powershell(&format!(
        "$pkg = {CODEX_APPX_QUERY} | Select-Object -First 1; if ($pkg) {{ [string]($pkg.PackageFamilyName + '!App') }}"
    ))
    .ok()
    .and_then(stdout_first_line)
}

/// shell 启动拿不到子进程句柄时，在 `timeout` 内 best-effort 按进程名取一次 Codex 应用 pid。
/// pid 只是「停止」时精确杀进程的额外保险（App 模式停止/监控本就按进程名兜底），所以只
/// 轻量探一小会儿：拿到就记、到点没拿到就返回 None，绝不为它长时间空转。
#[cfg(target_os = "windows")]
fn resolve_codex_app_pid_within(timeout: std::time::Duration) -> Option<u32> {
    let started = std::time::Instant::now();
    loop {
        if let Ok(output) = run_powershell(
            "(Get-Process -Name Codex,ChatGPT -ErrorAction SilentlyContinue | Select-Object -First 1).Id",
        ) {
            if let Ok(pid) = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<u32>()
            {
                return Some(pid);
            }
        }
        if started.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// 构建 CLI 启动命令（用默认 `~/.codex`，配置已写好，直接跑 `codex`）。纯函数，便于测试。
pub fn build_cli_launch_command() -> String {
    "codex".to_string()
}

/// CLI 模式：开一个终端跑 `codex`（用默认 `~/.codex`，配置已写好）。返回终端进程 pid（用于停止时杀掉）。
pub fn launch_codex_cli() -> Result<Option<u32>, String> {
    let codex_cmd = build_cli_launch_command();
    #[cfg(target_os = "windows")]
    {
        let powershell_program = resolve_powershell_program()?;
        if let Ok(child) = Command::new("wt")
            .arg(&powershell_program)
            .args(["-NoExit", "-Command", &codex_cmd])
            .spawn()
        {
            return Ok(Some(child.id()));
        }
        Command::new("cmd")
            .args(["/d", "/s", "/c", "start", ""])
            .arg(&powershell_program)
            .args(["-NoExit", "-Command", &codex_cmd])
            .spawn()
            .map_err(|e| format!("打开终端失败: {e}"))?;
        Ok(None)
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!("tell application \"Terminal\" to do script \"{codex_cmd}\"");
        Command::new("osascript")
            .args(["-e", &script])
            .spawn()
            .map_err(|e| format!("打开终端失败: {e}"))?;
        Ok(None)
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        for term in ["x-terminal-emulator", "gnome-terminal", "konsole", "xterm"] {
            if let Ok(child) = Command::new(term).args(["-e", &codex_cmd]).spawn() {
                return Ok(Some(child.id()));
            }
        }
        Err("未找到可用终端".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_proxy_target_never_borrows_a_key_for_another_endpoint() {
        let local = "http://127.0.0.1:38317";
        for endpoint in ["", "http://127.0.0.1:38317/v1/"] {
            let (base, key) = proxy_target(local, endpoint, "", || "local".into()).unwrap();
            assert_eq!(proxy_base(&base), format!("{local}/v1"));
            assert_eq!(key, "local");
        }
        let other = "https://example.org/custom/v1";
        assert_eq!(proxy_target(local, other, "", || panic!()).unwrap().1, "");
        assert_eq!(
            proxy_target(local, other, " own ", || panic!()).unwrap().1,
            "own"
        );
        for invalid in [
            "file:///tmp",
            "https://user@example.org",
            "http://example.org?q=1",
        ] {
            assert!(proxy_target(local, invalid, "key", || panic!()).is_err());
        }
    }

    #[test]
    fn codex_proxy_lists_prefixed_and_future_ids_and_distinguishes_errors() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/custom/v1/", server.server_addr());
        let worker = std::thread::spawn(move || {
            for (code, body) in [
                (
                    200,
                    r#"{"data":[{"id":" gpt-6.3-astra "},{"id":"gpt-6.3-astra"},{"id":"tenant/gpt-7"},{"id":"  "}]}"#,
                ),
                (200, r#"{"data":[]}"#),
                (403, "private error"),
                (200, r#"{"wrong":[]}"#),
            ] {
                let req = server
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(req.url(), "/custom/v1/models");
                assert!(req.headers().iter().any(
                    |h| h.field.equiv("Authorization") && h.value.as_str() == "Bearer test-key"
                ));
                req.respond(tiny_http::Response::from_string(body).with_status_code(code))
                    .unwrap();
            }
        });
        let list = || fetch_proxy_codex_models(&url, "test-key");
        assert_eq!(list().unwrap(), ["gpt-6.3-astra", "tenant/gpt-7"]);
        assert!(list().unwrap().is_empty());
        assert_eq!(list().unwrap_err(), "unauthorized");
        assert_eq!(list().unwrap_err(), "invalid_response");
        worker.join().unwrap();
    }

    #[test]
    fn codex_launch_preflight_checks_current_model_without_sending_inference() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let local = format!("http://{}", server.server_addr());
        let worker = std::thread::spawn(move || {
            for (code, body) in [
                (200, r#"{"data":[{"id":"gpt-5.5"}]}"#),
                (200, r#"{"data":[{"id":"gpt-5.5"}]}"#),
                (200, r#"{"data":[{"id":"vendor/gpt-6.3-astra"}]}"#),
                (200, r#"{"data":[]}"#),
                (200, r#"{"data":[{"id":"gpt-6.3-astra"}]}"#),
                (401, "secret message"),
            ] {
                let req = server
                    .recv_timeout(std::time::Duration::from_secs(4))
                    .unwrap()
                    .unwrap();
                assert_eq!(req.method(), &tiny_http::Method::Get);
                assert_eq!(req.url(), "/v1/models");
                req.respond(tiny_http::Response::from_string(body).with_status_code(code))
                    .unwrap();
            }
        });
        let check = || check_local_model(&local, &format!("{local}/v1/"), "secret", "gpt-6.3-astra");
        assert!(check_local_model(&local, &local, "secret", " ").is_ok());
        assert!(check_local_model(&local, &format!("{local}/custom"), "secret", "custom").is_ok());
        let missing = check().unwrap_err();
        assert!(missing.contains("gpt-6.3-astra") && !missing.contains("secret"));
        check().unwrap();
        let denied = check().unwrap_err();
        assert!(denied.contains("密钥") && !denied.contains("secret"));
        worker.join().unwrap();
    }

    #[test]
    fn detects_codex_exe_under_windowsapps() {
        let tmp = std::env::temp_dir().join("ql_codex_detect_test_a");
        let _ = std::fs::remove_dir_all(&tmp);
        let app = tmp.join("OpenAI.Codex_26.608.1337.0_x64__hash").join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("Codex.exe"), b"x").unwrap();
        let found = detect_codex_app_path_in(&[tmp.clone()]);
        assert_eq!(found, Some(app.join("Codex.exe")));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detect_ignores_newer_codex_runtime_and_incomplete_updates() {
        let root = tempfile::tempdir().unwrap();
        let desktop = root.path().join("OpenAI.Codex_26.1209.5187.0_x64__h/app");
        let runtime = root
            .path()
            .join("OpenAI.CodexPrimaryRuntime.v26-1213-634-0_26.1213.634.0_x64__h/app");
        for dir in [&desktop, &runtime] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("Codex.exe"), b"x").unwrap();
        }
        std::fs::create_dir_all(root.path().join("OpenAI.Codex_27.0_x64__h/app/Codex.exe"))
            .unwrap();
        assert_eq!(
            detect_codex_app_path_in(&[root.path().to_owned()]),
            Some(desktop.join("Codex.exe"))
        );
    }

    #[test]
    fn cached_app_path_recovers_after_store_update_and_manual_retry() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old.exe");
        let new = root.path().join("new.exe");
        std::fs::write(&old, b"x").unwrap();
        let mut cache = CodexAppCache::default();
        assert_eq!(cache.resolve(false, || Some(old.clone())), Some(old.clone()));
        assert_eq!(cache.resolve(false, || panic!()), Some(old.clone()));
        std::fs::remove_file(old).unwrap();
        assert_eq!(cache.resolve(false, || None), None);
        assert_eq!(cache.resolve(false, || panic!()), None);
        std::fs::write(&new, b"x").unwrap();
        assert_eq!(cache.resolve(true, || Some(new.clone())), Some(new.clone()));
        assert_eq!(cache.resolve(false, || panic!()), Some(new));
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires an installed Microsoft Store Codex desktop app"]
    fn detects_registered_codex_desktop_package() {
        let exe = detect_codex_via_appx().expect("registered Codex desktop executable");
        let app_id = detect_codex_store_app_id().expect("Codex Store entry");
        assert!(exe.to_string_lossy().to_lowercase().contains("openai.codex_"));
        assert!(app_id.starts_with("OpenAI.Codex_"));
        assert_eq!(detect_codex_app_path(), Some(exe.clone()));
        println!("{} ({app_id})", exe.display());
    }

    #[test]
    fn detects_chatgpt_app_bundle_on_macos_layout() {
        let tmp = std::env::temp_dir().join("ql_codex_detect_chatgpt_app");
        let _ = std::fs::remove_dir_all(&tmp);
        let macos = tmp.join("ChatGPT.app").join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        let exe = macos.join("ChatGPT");
        std::fs::write(&exe, b"x").unwrap();

        let found = detect_codex_app_path_in(&[tmp.clone()]);

        assert_eq!(found, Some(exe));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detects_codex_bundle_with_renamed_chatgpt_executable() {
        // 真机实测:外壳仍叫 Codex.app,里面的主程序已改名成 ChatGPT。旧的死绑配对
        // （Codex.app→Codex / ChatGPT.app→ChatGPT）两条都不中,必须实读 Contents/MacOS。
        let tmp = std::env::temp_dir().join("ql_codex_detect_codex_app_chatgpt_exe");
        let _ = std::fs::remove_dir_all(&tmp);
        let macos = tmp.join("Codex.app").join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        let exe = macos.join("ChatGPT");
        std::fs::write(&exe, b"x").unwrap();

        let found = detect_codex_app_path_in(&[tmp.clone()]);

        assert_eq!(found, Some(exe));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detect_picks_highest_version() {
        let tmp = std::env::temp_dir().join("ql_codex_detect_test_b");
        let _ = std::fs::remove_dir_all(&tmp);
        for dir in [
            "OpenAI.Codex_1.2.0_x64__h",
            "OpenAI.Codex_26.608.1337.0_x64__h",
        ] {
            let app = tmp.join(dir).join("app");
            std::fs::create_dir_all(&app).unwrap();
            std::fs::write(app.join("Codex.exe"), b"x").unwrap();
        }
        let found = detect_codex_app_path_in(&[tmp.clone()]).unwrap();
        assert!(found.to_string_lossy().contains("26.608.1337.0"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn builds_codex_auth_json_from_proxy_account() {
        let src = json!({
            "access_token": "AT",
            "id_token": "IT",
            "refresh_token": "RT",
            "account_id": "ACC",
            "last_refresh": "2026-06-10T11:04:53+08:00",
            "email": "x@example.com",
            "type": "codex",
            "disabled": true,
        });
        let auth = build_codex_auth_json(&src);
        assert_eq!(auth["auth_mode"], "chatgpt");
        assert!(auth["OPENAI_API_KEY"].is_null());
        assert_eq!(auth["tokens"]["id_token"], "IT");
        assert_eq!(auth["tokens"]["access_token"], "AT");
        assert_eq!(auth["tokens"]["refresh_token"], "RT");
        assert_eq!(auth["tokens"]["account_id"], "ACC");
        assert_eq!(auth["last_refresh"], "2026-06-10T11:04:53+08:00");
    }

    #[test]
    fn cli_launch_command_runs_codex() {
        assert!(build_cli_launch_command().contains("codex"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn recognizes_windowsapps_paths_case_insensitively() {
        assert!(is_windowsapps_path(Path::new(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.609.3341.0_x64__2p2nqsd0c76g0\app\Codex.exe"
        )));
        assert!(is_windowsapps_path(Path::new(
            r"D:\windowsapps\pkg\app\Codex.exe"
        )));
        assert!(!is_windowsapps_path(Path::new(
            r"C:\Users\me\AppData\Local\Programs\Codex\Codex.exe"
        )));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn escapes_powershell_single_quotes() {
        assert_eq!(escape_powershell_single_quoted("plain"), "plain");
        assert_eq!(escape_powershell_single_quoted("it's"), "it''s");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn powershell_candidates_prefer_system_paths_and_include_pwsh() {
        let root = temp_codex_home("ql_powershell_candidates_system");
        let system_root = root.join("Windows");
        let program_files = root.join("Program Files");
        let system32 = system_root.join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let sysnative = system_root.join("Sysnative/WindowsPowerShell/v1.0/powershell.exe");
        let pwsh = program_files.join("PowerShell/7/pwsh.exe");
        for path in [&system32, &sysnative, &pwsh] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"").unwrap();
        }

        assert_eq!(
            powershell_candidates_from_roots(Some(&system_root), Some(&program_files)),
            vec![
                system32,
                sysnative,
                PathBuf::from("powershell.exe"),
                pwsh,
                PathBuf::from("pwsh.exe"),
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn powershell_candidates_fall_back_to_path_names_when_absolute_files_are_missing() {
        assert_eq!(
            powershell_candidates_from_roots(None, None),
            vec![PathBuf::from("powershell.exe"), PathBuf::from("pwsh.exe")]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn powershell_candidates_are_case_insensitively_deduplicated() {
        let mut candidates = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        push_unique_powershell_candidate(
            &mut candidates,
            &mut seen,
            PathBuf::from("PowerShell.exe"),
        );
        push_unique_powershell_candidate(
            &mut candidates,
            &mut seen,
            PathBuf::from("powershell.exe"),
        );

        assert_eq!(candidates, vec![PathBuf::from("PowerShell.exe")]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn powershell_candidate_runner_retries_only_not_found() {
        use std::io::{Error, ErrorKind};

        let candidates = vec![PathBuf::from("missing.exe"), PathBuf::from("available.exe")];
        let mut attempted = Vec::new();
        let (program, value) = try_powershell_candidates(&candidates, |candidate| {
            attempted.push(candidate.to_path_buf());
            if candidate == Path::new("missing.exe") {
                Err(Error::new(ErrorKind::NotFound, "missing"))
            } else {
                Ok(42)
            }
        })
        .unwrap();

        assert_eq!(program, PathBuf::from("available.exe"));
        assert_eq!(value, 42);
        assert_eq!(attempted, candidates);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn powershell_candidate_runner_preserves_other_errors() {
        use std::io::{Error, ErrorKind};

        let candidates = vec![PathBuf::from("denied.exe"), PathBuf::from("unused.exe")];
        let mut attempted = Vec::new();
        let error = try_powershell_candidates(&candidates, |candidate| -> std::io::Result<()> {
            attempted.push(candidate.to_path_buf());
            Err(Error::new(ErrorKind::PermissionDenied, "denied"))
        })
        .unwrap_err();

        assert_eq!(attempted, vec![PathBuf::from("denied.exe")]);
        assert!(error.contains("denied.exe"));
    }

    #[test]
    fn is_codex_auth_detects_by_type_and_tokens() {
        let value = json!({
            "access_token": "a", "id_token": "b", "refresh_token": "c", "type": "codex"
        });
        assert!(is_codex_auth("whatever.json", &value));
        let gemini = json!({ "access_token": "a", "type": "gemini" });
        assert!(!is_codex_auth("gemini-x.json", &gemini));
    }

    #[test]
    fn launch_backup_restores_existing_auth_and_config_files() {
        let home = temp_codex_home("ql_codex_launch_backup_existing");
        std::fs::create_dir_all(&home).unwrap();
        let auth_path = home.join("auth.json");
        let config_path = home.join("config.toml");
        std::fs::write(&auth_path, "original-auth").unwrap();
        std::fs::write(&config_path, "original-config").unwrap();

        write_launch_backup_in(&home, None).unwrap();
        std::fs::write(&auth_path, "quotio-auth").unwrap();
        std::fs::write(&config_path, "quotio-config").unwrap();

        restore_codex_state_from_launch_backup_in(&home).unwrap();

        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            "original-auth"
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "original-config"
        );
        assert!(!home.join("quotio-launch-backup.json").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn launch_backup_round_trips_prepared_then_marks_running_with_pid() {
        let home = temp_codex_home("ql_codex_launch_backup_session");
        let state = CodexLaunchSessionState {
            profile_id: "profile-b".to_string(),
            account_key: Some("codex-b".to_string()),
            launch_mode: "app".to_string(),
            pid: None,
            phase: CodexLaunchPhase::Prepared,
        };

        write_launch_backup_in(&home, Some(state.clone())).unwrap();
        assert_eq!(
            load_launch_backup_status_in(&home).unwrap(),
            LaunchBackupStatus::Managed(state.clone())
        );

        mark_launch_session_running_in(&home, Some(4242)).unwrap();
        assert_eq!(
            load_launch_backup_status_in(&home).unwrap(),
            LaunchBackupStatus::Managed(CodexLaunchSessionState {
                pid: Some(4242),
                phase: CodexLaunchPhase::Running,
                ..state
            })
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn keep_codex_login_restores_only_config_after_rollback_or_stop() {
        for running in [false, true] {
            let home = temp_codex_home("ql_codex_keep_login");
            let auth_dir = home.join("proxy-auth");
            std::fs::create_dir_all(&auth_dir).unwrap();
            let auth = home.join("auth.json");
            let config = home.join("config.toml");
            if running {
                std::fs::write(&auth, "original-login").unwrap();
            }
            std::fs::write(&config, "model_provider = \"openai\"").unwrap();
            let state = CodexLaunchSessionState {
                profile_id: "keep-login".into(),
                account_key: None,
                launch_mode: "app".into(),
                pid: None,
                phase: CodexLaunchPhase::Prepared,
            };
            write_launch_backup_in(&home, Some(state)).unwrap();
            std::fs::write(&config, "model_provider = \"cliproxyapi\"").unwrap();
            if running {
                mark_launch_session_running_in(&home, Some(1234)).unwrap();
            }
            let backup = read_json_for_test(&home.join(LAUNCH_BACKUP_FILE));
            assert!(backup["auth_json"].is_null());
            assert!(backup["session"]["account_key"].is_null());
            // Codex 自行登录或刷新后，停止、启动失败回滚都必须保留新凭证。
            std::fs::write(&auth, "latest-login").unwrap();
            assert_eq!(
                cleanup_managed_codex_disk_state_in(&home, &auth_dir).unwrap(),
                0
            );
            assert_eq!(std::fs::read_to_string(auth).unwrap(), "latest-login");
            assert_eq!(
                std::fs::read_to_string(config).unwrap(),
                "model_provider = \"openai\""
            );
            assert!(!home.join(LAUNCH_BACKUP_FILE).exists());
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    #[test]
    fn keep_codex_login_skips_unreadable_auth_but_requires_a_config_backup() {
        let home = temp_codex_home("ql_codex_keep_unreadable");
        std::fs::create_dir_all(home.join("auth.json")).unwrap();
        let state = CodexLaunchSessionState {
            profile_id: "keep-login".into(),
            account_key: None,
            launch_mode: "cli".into(),
            pid: None,
            phase: CodexLaunchPhase::Prepared,
        };
        write_launch_backup_in(&home, Some(state.clone())).unwrap();
        restore_codex_state_from_launch_backup_in(&home).unwrap();
        assert!(home.join("auth.json").is_dir());
        std::fs::create_dir(home.join("config.toml")).unwrap();
        assert!(write_launch_backup_in(&home, Some(state)).is_err());
        assert!(!home.join(LAUNCH_BACKUP_FILE).exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn managed_backup_without_phase_defaults_to_prepared() {
        let home = temp_codex_home("ql_codex_launch_backup_phase_compat");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(LAUNCH_BACKUP_FILE),
            r#"{
  "auth_json": null,
  "config_toml": null,
  "session": {
    "profile_id": "profile-old",
    "account_key": "codex-old",
    "launch_mode": "app",
    "pid": 8181
  }
}"#,
        )
        .unwrap();

        assert_eq!(
            load_launch_backup_status_in(&home).unwrap(),
            LaunchBackupStatus::Managed(CodexLaunchSessionState {
                profile_id: "profile-old".to_string(),
                account_key: Some("codex-old".to_string()),
                launch_mode: "app".to_string(),
                pid: Some(8181),
                phase: CodexLaunchPhase::Prepared,
            })
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn legacy_launch_backup_without_session_metadata_still_restores() {
        let home = temp_codex_home("ql_codex_launch_backup_legacy");
        std::fs::create_dir_all(&home).unwrap();
        let auth_path = home.join("auth.json");
        let config_path = home.join("config.toml");
        let backup_path = home.join(LAUNCH_BACKUP_FILE);
        let legacy_backup = br#"{
  "auth_json": "original-auth",
  "config_toml": "original-config"
}"#;
        std::fs::write(&backup_path, legacy_backup).unwrap();

        assert_eq!(
            load_launch_backup_status_in(&home).unwrap(),
            LaunchBackupStatus::Legacy
        );
        let original_backup_bytes = std::fs::read(&backup_path).unwrap();
        let error = mark_launch_session_running_in(&home, Some(4242))
            .expect_err("legacy backup has no managed session metadata");
        assert!(error.contains("会话元数据"));
        assert_eq!(std::fs::read(&backup_path).unwrap(), original_backup_bytes);

        std::fs::write(&auth_path, "quotio-auth").unwrap();
        std::fs::write(&config_path, "quotio-config").unwrap();
        restore_codex_state_from_launch_backup_in(&home).unwrap();

        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            "original-auth"
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "original-config"
        );
        assert!(!backup_path.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn launch_backup_removes_auth_and_config_that_did_not_exist_before_launch() {
        let home = temp_codex_home("ql_codex_launch_backup_missing");
        std::fs::create_dir_all(&home).unwrap();
        let auth_path = home.join("auth.json");
        let config_path = home.join("config.toml");

        write_launch_backup_in(&home, None).unwrap();
        std::fs::write(&auth_path, "quotio-auth").unwrap();
        std::fs::write(&config_path, "quotio-config").unwrap();

        restore_codex_state_from_launch_backup_in(&home).unwrap();

        assert!(!auth_path.exists());
        assert!(!config_path.exists());
        assert!(!home.join("quotio-launch-backup.json").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn launch_backup_does_not_overwrite_existing_restore_point() {
        let home = temp_codex_home("ql_codex_launch_backup_no_overwrite");
        std::fs::create_dir_all(&home).unwrap();
        let auth_path = home.join("auth.json");
        let config_path = home.join("config.toml");
        std::fs::write(&auth_path, "original-auth").unwrap();
        std::fs::write(&config_path, "original-config").unwrap();
        write_launch_backup_in(&home, None).unwrap();

        std::fs::write(&auth_path, "quotio-auth").unwrap();
        std::fs::write(&config_path, "quotio-config").unwrap();

        let error =
            write_launch_backup_in(&home, None).expect_err("existing restore point is preserved");
        assert!(error.contains("Codex 启动备份已存在"));

        restore_codex_state_from_launch_backup_in(&home).unwrap();
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            "original-auth"
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "original-config"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn managed_disk_cleanup_restores_backup_and_clears_markers() {
        let home = temp_codex_home("ql_codex_managed_disk_cleanup");
        let auth_dir = home.join("proxy-auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        let auth_path = home.join("auth.json");
        std::fs::write(&auth_path, "original-auth").unwrap();

        write_launch_backup_in(
            &home,
            Some(CodexLaunchSessionState {
                profile_id: "profile-prepared".to_string(),
                account_key: Some("codex-a".to_string()),
                launch_mode: "app".to_string(),
                pid: Some(7331),
                phase: CodexLaunchPhase::Prepared,
            }),
        )
        .unwrap();
        std::fs::write(&auth_path, "quotio-auth").unwrap();
        std::fs::write(
            auth_dir.join("codex-a.json"),
            r#"{"disabled":true,"quotio_bound_login_only":true,"quotio_previous_disabled":false}"#,
        )
        .unwrap();

        assert_eq!(
            cleanup_managed_codex_disk_state_in(&home, &auth_dir).unwrap(),
            1
        );

        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            "original-auth"
        );
        assert!(!home.join(LAUNCH_BACKUP_FILE).exists());
        let value = read_json_for_test(&auth_dir.join("codex-a.json"));
        assert_eq!(value["disabled"], false);
        assert!(value.get(BOUND_LOGIN_ONLY_FIELD).is_none());
        assert!(value.get(PREVIOUS_DISABLED_FIELD).is_none());
        assert_eq!(
            cleanup_managed_codex_disk_state_in(&home, &auth_dir).unwrap(),
            0
        );
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            "original-auth"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn managed_disk_cleanup_restores_backup_after_marker_error() {
        let home = temp_codex_home("ql_codex_managed_cleanup_marker_error");
        let auth_dir = home.join("proxy-auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        let auth_path = home.join("auth.json");
        std::fs::write(&auth_path, "original-auth").unwrap();

        write_launch_backup_in(&home, None).unwrap();
        std::fs::write(&auth_path, "quotio-auth").unwrap();
        std::fs::write(
            auth_dir.join("codex-broken.json"),
            r#"{"quotio_bound_login_only":true"#,
        )
        .unwrap();

        let error = cleanup_managed_codex_disk_state_in(&home, &auth_dir).unwrap_err();

        assert!(error.contains("codex-broken.json"));
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            "original-auth"
        );
        assert!(!home.join(LAUNCH_BACKUP_FILE).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn managed_disk_cleanup_aggregates_marker_and_restore_errors() {
        let home = temp_codex_home("ql_codex_managed_cleanup_aggregate_errors");
        let auth_dir = home.join("proxy-auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        std::fs::write(home.join(LAUNCH_BACKUP_FILE), "not-json").unwrap();
        for key in ["codex-broken-a", "codex-broken-b"] {
            std::fs::write(
                auth_dir.join(format!("{key}.json")),
                r#"{"quotio_bound_login_only":true"#,
            )
            .unwrap();
        }

        let error = cleanup_managed_codex_disk_state_in(&home, &auth_dir).unwrap_err();

        assert!(error.contains("codex-broken-a.json"));
        assert!(error.contains("codex-broken-b.json"));
        assert!(error.contains("解析 Codex 启动备份失败"));
        assert!(home.join(LAUNCH_BACKUP_FILE).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn marking_bound_account_disables_it_and_records_previous_state() {
        let dir = temp_codex_home("ql_codex_bound_mark");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("codex-a.json"),
            r#"{"type":"codex","email":"a@example.com","disabled":false,"access_token":"a","id_token":"i","refresh_token":"r"}"#,
        )
        .unwrap();

        mark_bound_account_login_only_in(&dir, "codex-a").unwrap();

        let value = read_json_for_test(&dir.join("codex-a.json"));
        assert_eq!(value["disabled"], true);
        assert_eq!(value["quotio_bound_login_only"], true);
        assert_eq!(value["quotio_previous_disabled"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn releasing_bound_account_restores_previous_disabled_state() {
        let dir = temp_codex_home("ql_codex_bound_release");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("codex-a.json"),
            r#"{"type":"codex","email":"a@example.com","disabled":false,"access_token":"a","id_token":"i","refresh_token":"r"}"#,
        )
        .unwrap();
        mark_bound_account_login_only_in(&dir, "codex-a").unwrap();

        release_bound_account_login_only_in(&dir, "codex-a").unwrap();

        let value = read_json_for_test(&dir.join("codex-a.json"));
        assert_eq!(value["disabled"], false);
        assert!(value.get("quotio_bound_login_only").is_none());
        assert!(value.get("quotio_previous_disabled").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn releasing_account_that_was_previously_disabled_keeps_it_disabled() {
        let dir = temp_codex_home("ql_codex_bound_release_disabled");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("codex-a.json"),
            r#"{"type":"codex","email":"a@example.com","disabled":true,"access_token":"a","id_token":"i","refresh_token":"r"}"#,
        )
        .unwrap();
        mark_bound_account_login_only_in(&dir, "codex-a").unwrap();

        release_bound_account_login_only_in(&dir, "codex-a").unwrap();

        let value = read_json_for_test(&dir.join("codex-a.json"));
        assert_eq!(value["disabled"], true);
        assert!(value.get("quotio_bound_login_only").is_none());
        assert!(value.get("quotio_previous_disabled").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconciling_bound_accounts_retains_active_then_clears_all() {
        let dir = temp_codex_home("ql_codex_bound_reconcile");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("codex-a.json"),
            r#"{"disabled":true,"quotio_bound_login_only":true,"quotio_previous_disabled":false}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("codex-b.json"),
            r#"{"disabled":true,"quotio_bound_login_only":true,"quotio_previous_disabled":true}"#,
        )
        .unwrap();
        std::fs::write(dir.join("unrelated.json"), "not-json").unwrap();

        assert_eq!(
            reconcile_login_only_markers_in(&dir, Some("CODEX-B")).unwrap(),
            1
        );

        let released = read_json_for_test(&dir.join("codex-a.json"));
        assert_eq!(released["disabled"], false);
        assert!(released.get(BOUND_LOGIN_ONLY_FIELD).is_none());
        assert!(released.get(PREVIOUS_DISABLED_FIELD).is_none());
        let retained = read_json_for_test(&dir.join("codex-b.json"));
        assert_eq!(retained["disabled"], true);
        assert_eq!(retained[BOUND_LOGIN_ONLY_FIELD], true);
        assert_eq!(retained[PREVIOUS_DISABLED_FIELD], true);

        assert_eq!(reconcile_login_only_markers_in(&dir, None).unwrap(), 1);

        let released = read_json_for_test(&dir.join("codex-b.json"));
        assert_eq!(released["disabled"], true);
        assert!(released.get(BOUND_LOGIN_ONLY_FIELD).is_none());
        assert!(released.get(PREVIOUS_DISABLED_FIELD).is_none());
        assert_eq!(
            std::fs::read_to_string(dir.join("unrelated.json")).unwrap(),
            "not-json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn changing_bound_account_releases_old_and_marks_new() {
        let dir = temp_codex_home("ql_codex_bound_change");
        std::fs::create_dir_all(&dir).unwrap();
        for key in ["codex-a", "codex-b"] {
            std::fs::write(
                dir.join(format!("{key}.json")),
                format!(
                    r#"{{"type":"codex","email":"{key}@example.com","disabled":false,"access_token":"a","id_token":"i","refresh_token":"r"}}"#
                ),
            )
            .unwrap();
        }
        mark_bound_account_login_only_in(&dir, "codex-a").unwrap();

        apply_bound_account_selection_in(&dir, "codex-a", "codex-b").unwrap();

        let old = read_json_for_test(&dir.join("codex-a.json"));
        let new = read_json_for_test(&dir.join("codex-b.json"));
        assert_eq!(old["disabled"], false);
        assert!(old.get("quotio_bound_login_only").is_none());
        assert_eq!(new["disabled"], true);
        assert_eq!(new["quotio_bound_login_only"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn read_json_for_test(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn temp_codex_home(prefix: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos))
    }
}
