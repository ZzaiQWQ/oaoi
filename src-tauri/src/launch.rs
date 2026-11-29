use crate::installer::{
    download_file_if_needed_cancelable, download_file_with_progress,
    library_maven_base_for_loader, loader_download_manager, loader_download_options,
    maven_name_to_path, native_library_for_java_arch,
    needs_library_jar_check, parallel_download, safe_maven_path,
    vanilla,
};
use crate::instance::{
    assets_dir, detect_loader, game_argument_rules_allowed, libraries_dir,
    load_merged_version_json_for_launch, natives_dir as version_natives_dir, resolve_game_dir,
    resolved_assets_dir, safe_path_name, scoped_task_key, validate_java_classpath_path,
    version_dir, version_jar_path, version_json_path, version_main_class, version_rules_allowed,
};
use std::collections::{HashMap, HashSet};
use std::io::Write;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tauri::Emitter;

#[cfg(windows)]
#[path = "launch_arguments.rs"]
pub(crate) mod arguments;

#[cfg(windows)]
#[path = "launch_running.rs"]
mod persistent_running;

#[derive(serde::Deserialize)]
pub struct LaunchOptions {
    pub java_path: String,
    pub game_dir: String,
    pub version_name: String,
    pub expected_instance_identity: String,
    pub player_name: String,
    pub memory_mb: u32,
    pub server_ip: Option<String>,
    pub server_port: Option<u16>,
    pub access_token: Option<String>,
    pub access_token_expires_at_ms: Option<u64>,
    pub uuid: Option<String>,
    pub online_account_access_token: Option<String>,
    pub online_account_uuid: Option<String>,
    pub custom_jvm_args: Option<String>,
    pub launch_task_id: Option<String>,
    startup_timing: Option<FrontendStartupTiming>,
    #[serde(default)]
    pub full_repair: bool,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct FrontendStartupTiming {
    frontend_ms: u64,
    java_ms: u64,
}

impl LaunchOptions {
    fn ensure_online_access_current(&self) -> Result<(), LaunchError> {
        if active_launch_token(self.access_token.as_deref()).is_some()
            && self.access_token_expires_at_ms.is_some_and(|expires| {
                u128::from(expires) <= crate::current_unix_millis()
            })
        {
            return Err(LaunchError::online_account_expired());
        }
        Ok(())
    }
}

#[derive(Debug, serde::Serialize)]
#[serde(untagged)]
pub enum LaunchError {
    Message(String),
    OnlineAccountExpired {
        kind: &'static str,
        message: &'static str,
    },
    RepairCancelled {
        kind: &'static str,
        message: &'static str,
    },
    Crash {
        kind: &'static str,
        #[serde(flatten)]
        report: LaunchCrash,
    },
}

impl LaunchError {
    fn online_account_expired() -> Self {
        Self::OnlineAccountExpired {
            kind: "online-account-expired",
            message: crate::offline_policy::ONLINE_ACCOUNT_EXPIRED_MESSAGE,
        }
    }
}

impl From<crate::offline_policy::AccountVerificationError> for LaunchError {
    fn from(error: crate::offline_policy::AccountVerificationError) -> Self {
        use crate::offline_policy::AccountVerificationError;

        match error {
            AccountVerificationError::TokenExpired => Self::online_account_expired(),
            AccountVerificationError::Denied(message) | AccountVerificationError::Unavailable(message) => Self::Message(message),
        }
    }
}

impl From<String> for LaunchError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for LaunchError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_string())
    }
}

#[derive(Debug, serde::Serialize)]
pub struct LaunchCrash {
    version: String,
    launch_task_id: Option<String>,
    exit_code: i32,
    diagnosis: String,
    log_tail: String,
    crash_report: String,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum LaunchResult {
    Started(String),
    Exited {
        kind: &'static str,
        exit_code: i32,
    },
}

#[derive(Clone)]
struct OfflineSkinProfile {
    uuid: String,
    user_properties: String,
    cached_at_unix: u64,
}

struct OfflineSkinLookup {
    cached: Option<OfflineSkinProfile>,
    receiver: Option<std::sync::mpsc::Receiver<Option<OfflineSkinProfile>>>,
}

const LAUNCH_WINDOW_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const OFFLINE_SKIN_CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_NATIVE_ARCHIVE_ENTRIES: usize = 4_096;
const MAX_NATIVE_TOTAL_SIZE: u64 = 512 * 1024 * 1024;
static NATIVE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn running_instance_state(task_key: &str) -> Result<Arc<Mutex<bool>>, String> {
    type RunningStates = HashMap<String, Weak<Mutex<bool>>>;
    static RUNNING: OnceLock<Mutex<RunningStates>> = OnceLock::new();
    let mut states = RUNNING
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| "游戏运行状态索引锁已损坏".to_string())?;
    if let Some(state) = states.get(task_key).and_then(Weak::upgrade) {
        return Ok(state);
    }
    states.retain(|_, state| state.strong_count() > 0);
    let state = Arc::new(Mutex::new(false));
    states.insert(task_key.to_owned(), Arc::downgrade(&state));
    Ok(state)
}

fn offline_skin_cache() -> &'static Mutex<HashMap<String, OfflineSkinProfile>> {
    static CACHE: OnceLock<Mutex<HashMap<String, OfflineSkinProfile>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

struct RunningGameRegistration {
    state: Arc<Mutex<bool>>,
    #[cfg(windows)]
    persistent: Option<persistent_running::Registration>,
}

fn running_instance_key(game_dir: &str, version_name: &str) -> String {
    scoped_task_key(game_dir, version_name)
}

impl RunningGameRegistration {
    fn prepare_spawn(&mut self) -> Result<(), String> {
        #[cfg(windows)]
        self.persistent
            .as_mut()
            .ok_or("游戏运行登记已失效")?
            .prepare_spawn()?;
        Ok(())
    }

    fn cancel_spawn(&mut self) {
        #[cfg(windows)]
        if let Some(persistent) = self.persistent.as_mut() {
            persistent.cancel_spawn();
        }
    }

    fn attach_process(&mut self, child: &std::process::Child) -> Result<(), String> {
        #[cfg(windows)]
        self.persistent
            .as_mut()
            .ok_or("游戏运行登记已失效")?
            .attach(child)?;
        #[cfg(not(windows))]
        let _ = child;
        Ok(())
    }
}

impl Drop for RunningGameRegistration {
    fn drop(&mut self) {
        if let Ok(mut running) = self.state.lock() {
            // 同一实例的状态查询需等磁盘记录完成清理，其他实例可以继续访问。
            #[cfg(windows)]
            drop(self.persistent.take());
            *running = false;
        }
    }
}

fn reserve_instance_launch(
    game_dir: &str,
    version_name: &str,
) -> Result<RunningGameRegistration, String> {
    let task_key = running_instance_key(game_dir, version_name);
    let state = running_instance_state(&task_key)?;
    let mut running = state
        .lock()
        .map_err(|_| "游戏运行状态锁已损坏".to_string())?;
    if *running {
        return Err(format!("版本 {} 已在运行，请勿重复启动", version_name));
    }
    #[cfg(windows)]
    let persistent = {
        // 旧版本可能在升级前用折叠键启动了游戏，仍须保护该实例直至退出。
        if legacy_running_record_exists(game_dir, version_name, &task_key)? {
            return Err(format!("版本 {} 已在运行，请勿重复启动", version_name));
        }
        persistent_running::Registration::reserve(game_dir, &task_key)?
    };
    *running = true;
    drop(running);
    Ok(RunningGameRegistration {
        state,
        #[cfg(windows)]
        persistent: Some(persistent),
    })
}

pub fn is_instance_running(game_dir: &str, version_name: &str) -> Result<bool, String> {
    let task_key = running_instance_key(game_dir, version_name);
    let state = running_instance_state(&task_key)?;
    let running = state
        .lock()
        .map_err(|_| "游戏运行状态锁已损坏".to_string())?;
    if *running {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        if legacy_running_record_exists(game_dir, version_name, &task_key)? {
            return Ok(true);
        }
        return persistent_running::is_running(game_dir, &task_key);
    }
    #[cfg(not(windows))]
    Ok(false)
}

#[cfg(windows)]
fn legacy_running_record_exists(
    game_dir: &str,
    version_name: &str,
    task_key: &str,
) -> Result<bool, String> {
    let folded = crate::instance::folded_scoped_task_key(game_dir, version_name);
    let old_key = crate::instance::legacy_scoped_task_key(game_dir, version_name);
    persistent_running::legacy_running(game_dir, &[task_key, &folded, &old_key])
}

#[cfg(windows)]
pub(crate) fn install_marker_owner_running(
    pid: u32,
    modified: std::time::SystemTime,
) -> Result<bool, String> {
    persistent_running::pid_was_running_when(pid, modified)
}

#[cfg(windows)]
type Hwnd = isize;

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn EnumWindows(callback: unsafe extern "system" fn(Hwnd, isize) -> i32, lparam: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: Hwnd, process_id: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
}

#[cfg(windows)]
struct WindowSearch {
    pid: u32,
    found: bool,
}

#[cfg(windows)]
unsafe extern "system" fn enum_windows_for_pid(hwnd: Hwnd, lparam: isize) -> i32 {
    let search = &mut *(lparam as *mut WindowSearch);
    let mut window_pid = 0_u32;
    GetWindowThreadProcessId(hwnd, &mut window_pid);
    if window_pid == search.pid && IsWindowVisible(hwnd) != 0 {
        search.found = true;
        return 0;
    }
    1
}

#[cfg(windows)]
fn process_has_visible_window(pid: u32) -> bool {
    let mut search = WindowSearch { pid, found: false };
    unsafe {
        EnumWindows(
            enum_windows_for_pid,
            &mut search as *mut WindowSearch as isize,
        );
    }
    search.found
}

#[cfg(not(windows))]
fn process_has_visible_window(_pid: u32) -> bool {
    true
}

fn wait_for_game_window(
    child: &mut std::process::Child,
    pid: u32,
    observer: &GameExitObserver,
) -> Result<Option<i32>, LaunchError> {
    let started = Instant::now();
    loop {
        if process_has_visible_window(pid) {
            return Ok(None);
        }

        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("检查游戏进程失败: {}", e))?
        {
            return observer
                .classify_exit(status)
                .map(Some)
                .map_err(|report| LaunchError::Crash {
                    kind: "game-crashed",
                    report,
                });
        }

        if started.elapsed() >= LAUNCH_WINDOW_WAIT_TIMEOUT {
            return Err("等待游戏窗口超时，游戏退出后仍会收集诊断".into());
        }

        std::thread::sleep(Duration::from_millis(500));
    }
}

fn launch_log_preview(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}... (truncated)", preview)
    } else {
        preview
    }
}

fn is_sensitive_launch_argument_name(argument: &str) -> bool {
    let name = argument
        .split_once('=')
        .map(|(name, _)| name)
        .unwrap_or(argument)
        .to_ascii_lowercase();
    name.starts_with('-') && (name.contains("token") || name.contains("session"))
}

fn active_launch_token(token: Option<&str>) -> Option<&str> {
    token.map(str::trim).filter(|token| !token.is_empty() && *token != "0")
}

fn redact_launch_argument(args: &[String], index: usize, access_token: Option<&str>) -> String {
    let argument = args.get(index).map(String::as_str).unwrap_or_default();
    if index > 0
        && !args[index - 1].contains('=')
        && is_sensitive_launch_argument_name(&args[index - 1])
    {
        return "*****(已隐藏)".to_string();
    }
    if is_sensitive_launch_argument_name(argument) {
        if let Some((name, _)) = argument.split_once('=') {
            return format!("{}=*****(已隐藏)", name);
        }
    }

    let Some(token) = active_launch_token(access_token) else {
        return argument.to_string();
    };
    if argument.contains(token) {
        argument.replace(token, "*****(已隐藏)")
    } else {
        argument.to_string()
    }
}

fn fetch_offline_skin_profile(player_name: &str) -> Option<OfflineSkinProfile> {
    let name = player_name.trim();
    if !valid_offline_player_name(name) {
        return None;
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;

    let profile_url = format!(
        "https://api.mojang.com/users/profiles/minecraft/{}",
        urlencoding::encode(name)
    );
    let profile_resp = client.get(profile_url).send().ok()?;
    if !profile_resp.status().is_success() {
        return None;
    }
    let profile_json: serde_json::Value = profile_resp.json().ok()?;
    let uuid = profile_json.get("id")?.as_str()?.to_string();

    let texture_url = format!(
        "https://sessionserver.mojang.com/session/minecraft/profile/{}?unsigned=false",
        uuid
    );
    let texture_resp = client.get(texture_url).send().ok()?;
    if !texture_resp.status().is_success() {
        return None;
    }
    let texture_json: serde_json::Value = texture_resp.json().ok()?;
    let textures = texture_json
        .get("properties")
        .and_then(|p| p.as_array())
        .and_then(|properties| {
            properties
                .iter()
                .find(|p| p.get("name").and_then(|n| n.as_str()) == Some("textures"))
        });

    let user_properties = offline_texture_user_properties(textures);

    Some(OfflineSkinProfile {
        uuid,
        user_properties,
        cached_at_unix: current_unix_seconds(),
    })
}

fn offline_texture_user_properties(texture: Option<&serde_json::Value>) -> String {
    let value = texture
        .and_then(|texture| texture.get("value"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty());
    // 旧版 Authlib 的用户属性对象要求字符串数组，不能嵌入档案属性对象。
    value
        .map(|value| serde_json::json!({ "textures": [value] }).to_string())
        .unwrap_or_else(|| "{}".to_string())
}

fn valid_offline_player_name(name: &str) -> bool {
    (3..=16).contains(&name.len())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn current_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn valid_cached_offline_skin(profile: &OfflineSkinProfile) -> bool {
    profile.uuid.len() == 32
        && profile.uuid.chars().all(|ch| ch.is_ascii_hexdigit())
        && serde_json::from_str::<serde_json::Value>(&profile.user_properties).is_ok_and(|value| {
            value.as_object().is_some_and(|properties| {
                properties.values().all(|values| {
                    values
                        .as_array()
                        .is_some_and(|values| values.iter().all(serde_json::Value::is_string))
                })
            })
        })
}

fn load_offline_skin_profile(player_name: &str) -> Option<OfflineSkinProfile> {
    if !valid_offline_player_name(player_name) {
        return None;
    }
    let profile = offline_skin_cache()
        .lock()
        .ok()?
        .get(&player_name.to_ascii_lowercase())
        .cloned()?;
    valid_cached_offline_skin(&profile).then_some(profile)
}

fn offline_skin_cache_is_fresh(profile: &OfflineSkinProfile) -> bool {
    if profile.user_properties == "{}" {
        return false;
    }
    let now = current_unix_seconds();
    profile.cached_at_unix <= now.saturating_add(300)
        && now.saturating_sub(profile.cached_at_unix) <= OFFLINE_SKIN_CACHE_TTL.as_secs()
}

fn save_offline_skin_profile(
    player_name: &str,
    profile: &OfflineSkinProfile,
) -> Result<(), String> {
    if !valid_offline_player_name(player_name) || !valid_cached_offline_skin(profile) {
        return Err("离线皮肤缓存内容无效".to_string());
    }
    offline_skin_cache()
        .lock()
        .map_err(|_| "离线皮肤缓存锁已损坏".to_string())?
        .insert(player_name.to_ascii_lowercase(), profile.clone());
    Ok(())
}

fn begin_offline_skin_lookup(player_name: &str) -> OfflineSkinLookup {
    let cached = load_offline_skin_profile(player_name);
    if cached.as_ref().is_some_and(offline_skin_cache_is_fresh)
        || !valid_offline_player_name(player_name)
    {
        return OfflineSkinLookup {
            cached,
            receiver: None,
        };
    }

    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let player_name = player_name.to_string();
    std::thread::spawn(move || {
        let profile = fetch_offline_skin_profile(&player_name);
        if let Some(profile) = profile.as_ref() {
            if save_offline_skin_profile(&player_name, profile).is_ok() {
                eprintln!("[launch] offline skin cache refreshed for {}", player_name);
            }
        }
        let _ = sender.send(profile);
    });
    OfflineSkinLookup {
        cached,
        receiver: Some(receiver),
    }
}

impl OfflineSkinLookup {
    fn resolve_without_waiting(self) -> Option<OfflineSkinProfile> {
        match self.receiver.and_then(|receiver| receiver.try_recv().ok()) {
            Some(Some(profile)) => Some(profile),
            _ => self.cached,
        }
    }
}

fn resolve_launch_identity(
    player_name: &str,
    online_uuid: Option<&str>,
    skin_lookup: Option<OfflineSkinLookup>,
) -> (String, Option<OfflineSkinProfile>) {
    // 纹理查询结果不参与离线玩家身份的计算。
    let uuid = online_uuid
        .map(str::to_string)
        .unwrap_or_else(|| offline_player_uuid(player_name));
    let profile = skin_lookup.and_then(OfflineSkinLookup::resolve_without_waiting);
    (uuid, profile)
}

// 旧版 minecraftArguments 会带 Windows 路径，反斜杠必须原样保留。
fn split_command_args(input: &str, legacy_template: bool) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_arg = false;

    for ch in input.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            in_arg = true;
            continue;
        }

        // 自定义 JVM 参数保留路径内的单引号，也兼容整个参数或选项值外的单引号。
        if ch == '"'
            || (ch == '\'' && (legacy_template || !in_arg || current.ends_with(['=', ':'])))
        {
            quote = Some(ch);
            in_arg = true;
            continue;
        }

        if ch.is_whitespace() {
            if in_arg {
                args.push(std::mem::take(&mut current));
                in_arg = false;
            }
            continue;
        }

        current.push(ch);
        in_arg = true;
    }

    if quote.is_some() {
        return Err("JVM 参数引号未闭合".to_string());
    }
    if in_arg {
        args.push(current);
    }

    Ok(args)
}

fn expand_legacy_game_arguments(
    template: &str,
    replacements: &[(&str, &str)],
) -> Result<Vec<String>, String> {
    // 只拆分模板；路径中的空格和替换值中的 JSON 引号必须原样作为一个参数传入。
    Ok(split_command_args(template, true)?
        .into_iter()
        .map(|argument| {
            replacements
                .iter()
                .fold(argument, |value, (key, replacement)| {
                    value.replace(key, replacement)
                })
        })
        .collect())
}

fn legacy_auth_session(access_token: Option<&str>, uuid: &str) -> String {
    // 旧版正版 session 同时包含令牌和玩家 UUID。
    match access_token.filter(|token| !token.trim().is_empty() && *token != "0") {
        Some(token) => format!("token:{}:{}", token, uuid.replace('-', "")),
        None => "0".to_string(),
    }
}

fn is_manually_supplied_game_argument(argument: &str) -> bool {
    matches!(
        argument,
        "--username"
            | "--version"
            | "--gameDir"
            | "--assetsDir"
            | "--assetIndex"
            | "--uuid"
            | "--accessToken"
            | "--userType"
            | "--versionType"
    )
}

fn append_extra_game_arguments(
    args: &mut Vec<String>,
    game_args: &[serde_json::Value],
    java_arch: &str,
    user_properties: &str,
) {
    let mut active = Vec::with_capacity(game_args.len());
    for argument in game_args {
        if let Some(value) = argument.as_str() {
            active.push(value);
        } else if argument.is_object()
            && game_argument_rules_allowed(argument.get("rules"), java_arch)
        {
            match &argument["value"] {
                serde_json::Value::String(value) => active.push(value.as_str()),
                serde_json::Value::Array(values) => {
                    active.extend(values.iter().filter_map(serde_json::Value::as_str));
                }
                _ => {}
            }
        }
    }
    let mut index = 0;
    while let Some(&argument) = active.get(index) {
        if is_manually_supplied_game_argument(argument) {
            index += 1;
            if active
                .get(index)
                .is_some_and(|value| !value.starts_with("--"))
            {
                index += 1;
            }
            continue;
        }

        if argument.starts_with("--") {
            if let Some(&value) = active.get(index + 1) {
                if value.contains("${") {
                    let resolved = value.replace("${user_properties}", user_properties);
                    if !resolved.contains("${") {
                        args.push(argument.to_string());
                        args.push(resolved);
                    }
                    // 丢弃未解析的占位值时同时移除参数名，防止错位。
                    index += 2;
                    continue;
                }
            }
        }

        if !argument.contains("${") {
            args.push(argument.to_string());
        }
        index += 1;
    }
}

fn launch_file_ok(
    path: &std::path::Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> bool {
    if crate::downloader::fs::ensure_managed_path_safe(path).is_err() {
        return false;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if let Some(size) = expected_size {
        if meta.len() != size {
            return false;
        }
        if size == 0 {
            return false;
        }
    } else if meta.len() == 0 {
        return false;
    }
    if let Some(expected_sha1) = expected_sha1.filter(|sha1| !sha1.trim().is_empty()) {
        return crate::downloader::fs::stable_sha1_matches(path, expected_size, expected_sha1, cancel)
            .unwrap_or(false);
    }
    true
}

fn launch_replacement_pending(path: &std::path::Path) -> bool {
    let backup = crate::downloader::fs::replacement_backup_path(path);
    match std::fs::symlink_metadata(backup) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        _ => true,
    }
}

fn launch_file_needs_repair(
    path: &std::path::Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> bool {
    // 有未完成的替换时，交给下载器在目标锁下恢复或确认。
    launch_replacement_pending(path) || !launch_file_ok(path, expected_size, expected_sha1, cancel)
}

fn launch_jar_needs_repair(
    path: &std::path::Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> bool {
    launch_file_needs_repair(path, expected_size, expected_sha1, cancel)
        || (needs_library_jar_check(path, expected_sha1)
            && crate::downloader::fs::verify_jar_integrity(path, cancel).is_err())
}

fn reuse_launch_jar_replacement(
    destination: &Path,
    size: Option<u64>,
    sha1: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, String> {
    vanilla::reuse_launch_replacement(
        destination, sha1.is_some_and(sha1_like),
        || check_launch_repair_cancel(cancel),
        |path| Ok(launch_file_ok(path, size, sha1, cancel)
            && (!needs_library_jar_check(destination, sha1)
                || crate::downloader::fs::verify_jar_integrity(path, cancel).is_ok())),
    )
}

fn sha1_like(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn md5_digest(input: &[u8]) -> [u8; 16] {
    const SHIFT: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const TABLE: [u32; 64] = [
        0xd76a_a478,
        0xe8c7_b756,
        0x2420_70db,
        0xc1bd_ceee,
        0xf57c_0faf,
        0x4787_c62a,
        0xa830_4613,
        0xfd46_9501,
        0x6980_98d8,
        0x8b44_f7af,
        0xffff_5bb1,
        0x895c_d7be,
        0x6b90_1122,
        0xfd98_7193,
        0xa679_438e,
        0x49b4_0821,
        0xf61e_2562,
        0xc040_b340,
        0x265e_5a51,
        0xe9b6_c7aa,
        0xd62f_105d,
        0x0244_1453,
        0xd8a1_e681,
        0xe7d3_fbc8,
        0x21e1_cde6,
        0xc337_07d6,
        0xf4d5_0d87,
        0x455a_14ed,
        0xa9e3_e905,
        0xfcef_a3f8,
        0x676f_02d9,
        0x8d2a_4c8a,
        0xfffa_3942,
        0x8771_f681,
        0x6d9d_6122,
        0xfde5_380c,
        0xa4be_ea44,
        0x4bde_cfa9,
        0xf6bb_4b60,
        0xbebf_bc70,
        0x289b_7ec6,
        0xeaa1_27fa,
        0xd4ef_3085,
        0x0488_1d05,
        0xd9d4_d039,
        0xe6db_99e5,
        0x1fa2_7cf8,
        0xc4ac_5665,
        0xf429_2244,
        0x432a_ff97,
        0xab94_23a7,
        0xfc93_a039,
        0x655b_59c3,
        0x8f0c_cc92,
        0xffef_f47d,
        0x8584_5dd1,
        0x6fa8_7e4f,
        0xfe2c_e6e0,
        0xa301_4314,
        0x4e08_11a1,
        0xf753_7e82,
        0xbd3a_f235,
        0x2ad7_d2bb,
        0xeb86_d391,
    ];

    let mut padded = input.to_vec();
    let bit_len = (padded.len() as u64).wrapping_mul(8);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut state = [0x6745_2301_u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for chunk in padded.chunks_exact(64) {
        let mut words = [0_u32; 16];
        for (index, word) in words.iter_mut().enumerate() {
            let offset = index * 4;
            *word = u32::from_le_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }

        let [mut a, mut b, mut c, mut d] = state;
        for index in 0..64 {
            let (value, word_index) = match index {
                0..=15 => ((b & c) | (!b & d), index),
                16..=31 => ((d & b) | (!d & c), (5 * index + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * index + 5) % 16),
                _ => (c ^ (b | !d), (7 * index) % 16),
            };
            let next = b.wrapping_add(
                a.wrapping_add(value)
                    .wrapping_add(TABLE[index])
                    .wrapping_add(words[word_index])
                    .rotate_left(SHIFT[index]),
            );
            a = d;
            d = c;
            c = b;
            b = next;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }

    let mut digest = [0_u8; 16];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    digest
}

fn offline_player_uuid(player_name: &str) -> String {
    let mut bytes = md5_digest(format!("OfflinePlayer:{}", player_name).as_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|byte| format!("{:02x}", byte)).collect()
}

fn validate_offline_player_name(name: &str) -> Result<(), String> {
    // 游戏读取用户名时按 Java 字符串长度限制，和界面输入框保持一致。
    if name.trim().is_empty() || name.encode_utf16().count() > 16 {
        return Err("离线玩家名长度须为 1 到 16 个字符，请在设置中修改".to_string());
    }
    Ok(())
}

fn asset_index_path_is_redirect(is_symlink: bool, file_attributes: u32) -> bool {
    // Windows 目录联接不一定表现为符号链接，必须同时检查重解析点标记。
    is_symlink || file_attributes & 0x400 != 0
}

fn validate_asset_index_component(path: &std::path::Path, directory: bool) -> Result<(), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("检查资源索引路径失败: {}", error)),
    };
    #[cfg(windows)]
    let file_attributes = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
    };
    #[cfg(not(windows))]
    let file_attributes = 0;
    if asset_index_path_is_redirect(metadata.file_type().is_symlink(), file_attributes)
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err(format!(
            "资源索引路径不是普通{}: {}",
            if directory { "目录" } else { "文件" },
            path.display()
        ));
    }
    Ok(())
}

fn safe_asset_index_path(
    game_dir: &std::path::Path,
    index_id: &str,
) -> Result<std::path::PathBuf, String> {
    let name = safe_path_name(index_id, "资源索引名称")?;
    let device_name = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let is_device_name = matches!(
        device_name.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        device_name.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    // 不修剪或改写名称，防止不同输入在 Windows 上指向同一个文件或备用数据流。
    if name != index_id
        || is_device_name
        || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
    {
        return Err(format!("非法资源索引名称: {}", index_id));
    }

    let assets = resolved_assets_dir(game_dir)?;
    // 允许共享 assets 根目录，其索引目录和文件不得重定向。
    let indexes = assets.join("indexes");
    validate_asset_index_component(&indexes, true)?;
    let path = indexes.join(format!("{}.json", name));
    validate_asset_index_component(&path, false)?;
    Ok(path)
}

fn read_valid_asset_index(
    path: &std::path::Path,
    expected_sha1: Option<&str>,
) -> Result<serde_json::Value, String> {
    let data = crate::instance::read_bounded_game_json(path, vanilla::MAX_ASSET_INDEX_BYTES)
        .map_err(|error| format!("读取资源索引失败: {error}"))?;
    if let Some(expected) = expected_sha1.filter(|value| sha1_like(value)) {
        let mut hasher = sha1_smol::Sha1::new();
        hasher.update(&data);
        let actual = hasher.digest().to_string();
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "资源索引校验失败: expected {}, got {}",
                expected, actual
            ));
        }
    }
    let json: serde_json::Value =
        serde_json::from_slice(&data).map_err(|e| format!("解析资源索引失败: {}", e))?;
    if !json.get("objects").is_some_and(|value| value.is_object()) {
        return Err("资源索引缺少 objects".to_string());
    }
    Ok(json)
}

fn read_launch_client_download(
    game_dir: &std::path::Path,
    jar_version: &str,
) -> Result<Option<serde_json::Value>, String> {
    // 客户端修复使用 JAR 实际所属版本的下载信息。
    let owner = version_dir(game_dir, jar_version);
    crate::instance::ensure_instance_published(&owner)?;
    let path = version_json_path(&owner, jar_version);
    crate::downloader::fs::ensure_managed_path_safe(&path)?;
    let bytes = match crate::instance::read_bounded_game_json(&path, crate::instance::MAX_VERSION_JSON_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取客户端 JAR 配置失败: {}", error)),
    };
    Ok(serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|json| json.get("downloads")?.get("client").cloned()))
}

const LAUNCH_REPAIR_CANCELLED: &str = "已取消启动前文件检查";

fn launch_repair_key(launch_task_id: &str) -> Option<String> {
    (launch_task_id.len() == 32 && launch_task_id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| format!("__oaoi_launch_repair__:{launch_task_id}"))
}

struct LaunchRepairRegistration {
    key: String,
    flag: Arc<AtomicBool>,
}

impl LaunchRepairRegistration {
    fn start(launch_task_id: Option<&str>) -> Result<Option<Self>, String> {
        launch_task_id.and_then(launch_repair_key).map(Self::register).transpose()
    }

    fn register(key: String) -> Result<Self, String> {
        let flag = crate::instance::try_register_cancel(&key)?;
        Ok(Self { key, flag })
    }
}

impl Drop for LaunchRepairRegistration {
    fn drop(&mut self) {
        crate::instance::unregister_cancel(&self.key);
    }
}

fn check_launch_repair_cancel(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(LAUNCH_REPAIR_CANCELLED.to_string());
    }
    Ok(())
}

fn launch_repair_result<T>(result: Result<T, String>, cancel: Option<&AtomicBool>) -> Result<T, LaunchError> {
    check_launch_repair_cancel(cancel).and(result).map_err(|error| {
        if error == LAUNCH_REPAIR_CANCELLED {
            LaunchError::RepairCancelled { kind: "launch-repair-cancelled", message: LAUNCH_REPAIR_CANCELLED }
        } else {
            error.into()
        }
    })
}

#[derive(Clone)]
struct LaunchRepairProgress {
    app: tauri::AppHandle,
    name: String,
    task_id: Option<String>,
    cancellable: bool,
}

impl LaunchRepairProgress {
    fn emit(&self, stage: &str, current: usize, total: usize, detail: &str) {
        self.emit_progress(stage, current, total, detail, false);
    }

    fn emit_repair(&self, stage: &str, current: usize, total: usize, detail: &str) {
        self.emit_progress(stage, current, total, detail, true);
    }

    fn emit_progress(&self, stage: &str, current: usize, total: usize, detail: &str, repairing: bool) {
        let _ = self.app.emit("install-progress", serde_json::json!({
            "name": self.name, "task_id": self.task_id, "stage": stage,
            "current": current, "total": total, "detail": detail, "cancellable": self.cancellable,
            "repairing": repairing,
        }));
    }
}

#[tauri::command]
pub fn cancel_launch_repair(launch_task_id: String) -> Result<String, String> {
    let key = launch_repair_key(&launch_task_id).ok_or("启动任务编号无效")?;
    crate::instance::cancel_install_task(&key)
}

struct BackgroundAssetRepair {
    assets: PathBuf,
    index_path: PathBuf,
    index: serde_json::Value,
}

impl BackgroundAssetRepair {
    fn start(self) {
        let worker = std::thread::Builder::new()
            .name("background-game-assets".to_string())
            .spawn(move || {
                // 在后台按实际索引路径去重，并纳入更新交接的文件任务保护。
                let key = format!(
                    "__oaoi_background_assets__:{}",
                    crate::instance::normalized_path_task_key(&self.index_path),
                );
                let Ok(task) = LaunchRepairRegistration::register(key) else {
                    return;
                };
                match vanilla::repair_modern_assets_for_launch(
                    &self.assets,
                    &self.index,
                    Some(&task.key),
                    false,
                    |_, _, _| {},
                ) {
                    Ok(Some(warning)) => eprintln!("[launch] 后台资源检查: {warning}"),
                    Ok(None) => {}
                    Err(error) => eprintln!("[launch] 后台资源补齐失败: {error}"),
                }
            });
        if let Err(error) = worker {
            eprintln!("[launch] 无法启动后台资源补齐: {error}");
        }
    }
}

struct PreparedLaunchFiles {
    logging_argument: Option<String>,
    virtual_assets: Option<PathBuf>,
    background_assets: Option<BackgroundAssetRepair>,
}

fn prepare_modern_launch_assets(
    index_path: &Path,
    index: serde_json::Value,
    full_repair: bool,
    cancel_name: Option<&str>,
    progress: impl Fn(&'static str, usize, usize) + Send + Sync + 'static,
) -> Result<Option<BackgroundAssetRepair>, String> {
    let assets = index_path
        .parent()
        .and_then(Path::parent)
        .ok_or("资源索引缺少资源根目录")?;
    if full_repair {
        vanilla::repair_modern_assets_for_launch(assets, &index, cancel_name, true, progress)?;
        return Ok(None);
    }
    // 普通启动只保留已验证的索引，资源对象的文件访问留到游戏窗口出现之后。
    Ok(Some(BackgroundAssetRepair {
        assets: assets.to_path_buf(),
        index_path: index_path.to_path_buf(),
        index,
    }))
}

fn repair_required_launch_files(
    progress: &LaunchRepairProgress,
    cancel_name: Option<&str>,
    cancel: Option<&AtomicBool>,
    game_dir: &std::path::Path,
    inst_dir: &std::path::Path,
    client_jar_path: &std::path::Path,
    client_download: Option<&serde_json::Value>,
    require_client_jar: bool,
    json: &serde_json::Value,
    full_repair: bool,
) -> Result<PreparedLaunchFiles, String> {
    let asset_index = json.get("assetIndex");
    let index_id = asset_index
        .and_then(|index| index["id"].as_str())
        .unwrap_or("unknown");
    // 资源索引路径须在修复下载前通过校验。
    let asset_index_path = asset_index
        .map(|_| safe_asset_index_path(game_dir, index_id))
        .transpose()?;
    let http = reqwest::blocking::Client::builder()
        .pool_max_idle_per_host(64)
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(60))
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| format!("创建启动修复下载客户端失败: {}", e))?;

    if json
        .get("logging")
        .and_then(|value| value.get("client"))
        .is_some()
    {
        progress.emit("logging", 0, 1, "检查日志安全配置...");
    }
    let logging_argument = vanilla::ensure_client_logging_config(game_dir, json, &http, true, cancel_name, || {
        progress.emit_repair("logging", 0, 1, "正在补齐日志安全配置...");
    })?;
    if logging_argument.is_some() {
        progress.emit("logging", 1, 1, "日志安全配置已就绪");
    }

    let client_url = client_download
        .and_then(|info| info["url"].as_str())
        .filter(|url| !url.trim().is_empty());
    let sha1 = client_download.and_then(|info| info["sha1"].as_str());
    let size = client_download.and_then(|info| info["size"].as_u64());
    let client_reused = reuse_launch_jar_replacement(client_jar_path, size, sha1, cancel)?;
    if let Some(url) = client_url.filter(|_| !client_reused) {
        if launch_jar_needs_repair(client_jar_path, size, sha1, cancel) {
            check_launch_repair_cancel(cancel)?;
            progress.emit_repair("client", 0, 1, "启动前修复版本 jar...");
            download_file_with_progress(&http, url, client_jar_path, sha1, size, true, cancel_name, {
                let progress = progress.clone();
                move |done, total| {
                    let total = total.unwrap_or_else(|| done.max(1)).max(1);
                    let current = done.min(usize::MAX as u64) as usize;
                    let total = total.min(usize::MAX as u64) as usize;
                    progress.emit_repair("client", current, total, "启动前修复版本 jar...");
                }
            })
            .map_err(|e| format!("启动前修复版本 jar 失败: {}", e))?;
            progress.emit("client", 1, 1, "版本 jar 修复完成");
        }
    } else if !client_reused && launch_replacement_pending(client_jar_path) {
        return Err("版本 JAR 有未完成的文件替换，缺少可用于修复的下载地址".to_string());
    } else if !client_reused && require_client_jar && launch_jar_needs_repair(client_jar_path, size, sha1, cancel) {
        return Err(format!(
            "缺少可用的客户端 JAR：{}。请修复或重新安装这个版本",
            client_jar_path.display()
        ));
    }

    let mut virtual_assets = None;
    let mut background_assets = None;
    check_launch_repair_cancel(cancel)?;
    if let (Some(asset_index), Some(index_path)) = (asset_index, asset_index_path.as_ref()) {
        let index_sha1 = asset_index.get("sha1").and_then(|v| v.as_str());
        // 客户端下载可能耗时较长，实际访问索引前重新确认目录和文件没有变成链接。
        validate_asset_index_component(index_path.parent().ok_or("资源索引缺少父目录")?, true)?;
        validate_asset_index_component(index_path, false)?;
        let replacement_pending = launch_replacement_pending(index_path);
        let index_reusable = !replacement_pending || vanilla::reuse_launch_replacement(
            index_path, index_sha1.is_some_and(sha1_like),
            || check_launch_repair_cancel(cancel),
            |path| Ok(read_valid_asset_index(path, index_sha1).is_ok()),
        )?;
        let cached = index_reusable.then(|| read_valid_asset_index(index_path, index_sha1).ok()).flatten();
        let index = match cached {
            Some(index) => index,
            None => {
                check_launch_repair_cancel(cancel)?;
                let request = vanilla::asset_index_repair_request(asset_index, index_id, index_path)?
                    .ok_or_else(|| format!(
                        "本地资源索引 {index_id} 缺失或损坏，版本配置未提供修复下载地址"
                    ))?;
                let manager = loader_download_manager(loader_download_options(1, 16), cancel_name)?;
                let _download = cancel_name.map(|key| crate::instance::register_download_manager(key, &manager));
                progress.emit_repair("assetIndex", 0, 0, "启动前修复资源索引...");
                manager.download_one(request, |_| {})
                    .map_err(|error| format!("启动前修复资源索引失败: {}", error))?;
                let index = read_valid_asset_index(index_path, index_sha1)?;
                progress.emit("assetIndex", 1, 1, "资源索引修复完成");
                index
            }
        };
        let asset_progress = {
            let progress = progress.clone();
            move |stage: &'static str, current: usize, total: usize| {
                progress.emit(stage, current, total, "正在准备游戏资源检查...");
            }
        };
        if index["virtual"].as_bool() == Some(true)
            || index["map_to_resources"].as_bool() == Some(true)
        {
            virtual_assets = vanilla::prepare_legacy_assets_for_launch(
                &http, game_dir, inst_dir, index_id, &index, cancel_name, asset_progress,
                || progress.emit_repair("assets", 0, 0, "正在补齐启动所需的旧版游戏资源..."),
            )?;
        } else {
            background_assets = prepare_modern_launch_assets(
                index_path, index, full_repair, cancel_name, asset_progress,
            )?;
        }
        if background_assets.is_none() {
            progress.emit("assets", 0, 0, "游戏资源检查完成");
        }
    }

    Ok(PreparedLaunchFiles { logging_argument, virtual_assets, background_assets })
}

fn launch_library_download_url(
    library: &serde_json::Value,
    artifact: Option<&serde_json::Value>,
    relative_path: &str,
    loader: &str,
    is_native: bool,
) -> Option<String> {
    if let Some(url) = artifact
        .and_then(|value| value.get("url"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return Some(url.to_owned());
    }
    let name = library["name"].as_str().unwrap_or("");
    if !is_native && crate::installer::installer_generated_client_library(name) {
        // 没有明确下载地址的 client 库由 Loader 安装处理器生成。
        return None;
    }
    if name.is_empty() && is_native && library["url"].as_str().is_none() {
        return None;
    }
    let base = library["url"]
        .as_str()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| library_maven_base_for_loader(name, loader, is_native));
    Some(format!("{}/{}", base.trim_end_matches('/'), relative_path))
}

struct LaunchLibraryArtifact<'a> {
    metadata: Option<&'a serde_json::Value>,
    path: String,
    sha1: Option<&'a str>,
    size: Option<u64>,
}

fn launch_library_artifact(lib: &serde_json::Value) -> Option<LaunchLibraryArtifact<'_>> {
    let metadata = lib
        .get("downloads")
        .and_then(|downloads| downloads.get("artifact"))
        .filter(|artifact| artifact.is_object());
    if metadata.is_none() && lib["natives"].is_object() {
        return None;
    }
    let path = metadata
        .and_then(|artifact| artifact["path"].as_str())
        .filter(|path| !path.trim().is_empty())
        .map(str::to_string)
        .or_else(|| lib["name"].as_str().map(maven_name_to_path))?;
    let sha1 = metadata
        .and_then(|artifact| artifact["sha1"].as_str())
        .or_else(|| lib["sha1"].as_str());
    let size = metadata
        .and_then(|artifact| artifact["size"].as_u64())
        .or_else(|| lib["size"].as_u64());
    Some(LaunchLibraryArtifact {
        metadata,
        path,
        sha1,
        size,
    })
}

fn prepare_launch_libraries(
    progress: &LaunchRepairProgress,
    cancel_name: Option<&str>,
    cancel: Option<&AtomicBool>,
    game_dir: &std::path::Path,
    json: &serde_json::Value,
    java_arch: &str,
    loader: &str,
) -> Result<Vec<(String, std::path::PathBuf)>, String> {
    let libs_dir = libraries_dir(game_dir);
    let mut prepared = Vec::new();
    let mut declarations = Vec::new();
    let mut processor_targets = Vec::new();

    if let Some(libs) = json.get("libraries").and_then(|value| value.as_array()) {
        for lib in libs {
            check_launch_repair_cancel(cancel)?;
            if !version_rules_allowed(lib.get("rules"), java_arch) {
                continue;
            }
            if let Some(native) = native_library_for_java_arch(lib, java_arch) {
                processor_targets.push(libs_dir.join(safe_maven_path(&native.path)?));
            }
            let library_name = lib.get("name").and_then(|value| value.as_str());
            let dedup_key = library_name
                .and_then(crate::installer::library_merge_key)
                .unwrap_or_default();

            let Some(artifact) = launch_library_artifact(lib) else {
                continue;
            };
            let relative_path = &artifact.path;

            let relative = safe_maven_path(relative_path)
                .map_err(|error| format!("非法依赖库路径 {}: {}", relative_path, error))?;
            let destination = libs_dir.join(relative);
            validate_java_classpath_path(&destination, "依赖库路径")?;
            let url = launch_library_download_url(
                lib, artifact.metadata, relative_path, loader, false,
            ).unwrap_or_default();
            declarations.push((url, destination.clone(), artifact.sha1.map(str::to_string), artifact.size));
            processor_targets.push(destination.clone());
            prepared.push((dedup_key, destination));
        }
    }

    if loader == "neoforge" {
        processor_targets.extend(crate::installer::neoforge::neoforge_launch_runtime_paths(json, &libs_dir)?);
    }
    crate::installer::recover_processor_publication_for_launch(&libs_dir, &processor_targets, cancel_name)?;

    let mut missing = Vec::new();
    for (urls, path, sha1, size) in crate::installer::dedupe_loader_download_tasks(declarations)? {
        check_launch_repair_cancel(cancel)?;
        let digest = sha1.as_deref();
        if reuse_launch_jar_replacement(&path, size, digest, cancel)?
            || !launch_jar_needs_repair(&path, size, digest, cancel)
        {
            continue;
        }
        if urls.is_empty() {
            return Err(format!("缺少 Loader 安装生成的依赖库，请重新安装加载器: {}", path.display()));
        }
        missing.extend(urls.into_iter().map(|url| (url, path.clone(), sha1.clone(), size)));
    }
    if loader == "neoforge" {
        // NeoForge 自己从共享库目录加载这些运行产物，不把它们加进 JVM 类路径。
        missing.extend(crate::installer::neoforge::neoforge_runtime_repairs(json, &libs_dir, cancel_name)?);
    }

    if !missing.is_empty() {
        let total = missing.len();
        progress.emit_repair("libraries", 0, total, &format!("启动前修复 {total} 个依赖库..."));
        let http = reqwest::blocking::Client::builder()
            .pool_max_idle_per_host(32)
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(60))
            .user_agent("OAOI-Launcher/1.0")
            .build()
            .map_err(|error| format!("创建依赖库下载客户端失败: {}", error))?;
        let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        parallel_download(&http, missing, &done, 32, true, cancel_name)
            .map_err(|error| format!("启动前修复依赖库失败: {}", error))?;
        progress.emit("libraries", total, total, "依赖库修复完成");
    }

    if let Some((_, missing_path)) = prepared.iter().find(|(_, path)| !path.is_file()) {
        return Err(format!("缺少必要的依赖库: {}", missing_path.display()));
    }
    Ok(prepared)
}

#[derive(serde::Deserialize, serde::Serialize)]
struct NativeExtractionManifest {
    revision: u32,
    java_arch: String,
    archives: Vec<String>,
    files: Vec<NativeExtractionFile>,
}

const NATIVE_EXTRACTION_REVISION: u32 = 3;
const NATIVE_MANIFEST_NAME: &str = ".oaoi-natives.json";
const NATIVE_MANIFEST_MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct NativeExtractionFile {
    name: String,
    size: u64,
    #[serde(default)]
    sha1: String,
}

fn native_manifest_is_ready(
    natives_dir: &std::path::Path,
    java_arch: &str,
    archive_hashes: &[String],
    cancel: Option<&AtomicBool>,
) -> bool {
    use std::io::Read;

    let marker = natives_dir.join(NATIVE_MANIFEST_NAME);
    let Ok(file) = crate::downloader::fs::open_stable_read(&marker) else {
        return false;
    };
    // 按实际读取字节限制缓存清单大小。
    let mut data = Vec::new();
    if file.take(NATIVE_MANIFEST_MAX_BYTES + 1).read_to_end(&mut data).is_err()
        || data.len() as u64 > NATIVE_MANIFEST_MAX_BYTES
    {
        return false;
    }
    let Ok(manifest) = serde_json::from_slice::<NativeExtractionManifest>(&data) else {
        return false;
    };
    if manifest.revision != NATIVE_EXTRACTION_REVISION
        || manifest.java_arch != java_arch
        || manifest.archives != archive_hashes
        || manifest.files.len() > MAX_NATIVE_ARCHIVE_ENTRIES
    {
        return false;
    }
    // 清单须覆盖完整目录，多余的旧 DLL 会触发重建。
    let mut expected = HashSet::from([NATIVE_MANIFEST_NAME.to_string()]);
    let valid_files = manifest.files.iter().all(|file| {
        sha1_like(&file.sha1)
            && safe_path_name(&file.name, "native文件名").is_ok_and(|name| {
                expected.insert(name.clone())
                    && launch_file_ok(&natives_dir.join(name), Some(file.size), Some(&file.sha1), cancel)
            })
    });
    valid_files && std::fs::read_dir(natives_dir).is_ok_and(|mut entries| {
        entries.all(|entry| entry.is_ok_and(|entry| {
            entry.file_name().to_str().is_some_and(|name| expected.remove(name))
        })) && expected.is_empty()
    })
}

fn ensure_native_archive_entry_limit(entry_count: usize) -> Result<(), String> {
    if entry_count > MAX_NATIVE_ARCHIVE_ENTRIES {
        return Err(format!(
            "native 库文件数量超过限制: {} > {}",
            entry_count, MAX_NATIVE_ARCHIVE_ENTRIES
        ));
    }
    Ok(())
}

fn checked_native_total(current: u64, added: u64, actual: bool) -> Result<u64, String> {
    let total = current
        .checked_add(added)
        .ok_or_else(|| "native 库展开大小溢出".to_string())?;
    if total > MAX_NATIVE_TOTAL_SIZE {
        let kind = if actual {
            "实际总展开"
        } else {
            "总展开"
        };
        return Err(format!("native 库{}大小超过限制: {} bytes", kind, total));
    }
    Ok(total)
}

fn native_archive_entry(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        ["dll", "so", "dylib"]
            .iter()
            .any(|supported| extension.eq_ignore_ascii_case(supported))
    })
}

fn validate_native_archive_limits(
    archive: &mut zip::ZipArchive<std::fs::File>,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    ensure_native_archive_entry_limit(archive.len())?;
    let mut declared_total = 0u64;
    for index in 0..archive.len() {
        check_launch_repair_cancel(cancel)?;
        let entry = archive
            .by_index(index)
            .map_err(|e| format!("读取 native 文件失败: {}", e))?;
        if native_archive_entry(entry.name()) {
            declared_total = checked_native_total(declared_total, entry.size(), false)?;
        }
    }
    Ok(())
}

fn select_native_archive_entries(
    archive: &mut zip::ZipArchive<std::fs::File>,
    natives_dir: &std::path::Path,
    java_arch: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<(usize, String)>, String> {
    validate_native_archive_limits(archive, cancel)?;
    #[cfg(windows)]
    let (mut has_dll, mut matched_dll) = (false, false);
    #[cfg(not(windows))]
    let _ = java_arch;
    let mut selected = Vec::new();
    let mut names = HashSet::new();
    for index in 0..archive.len() {
        check_launch_repair_cancel(cancel)?;
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("读取原生库失败: {error}"))?;
        if !native_archive_entry(entry.name()) || entry.is_dir() {
            continue;
        }
        let filename = safe_path_name(
            entry.name().rsplit('/').next().unwrap_or_default(),
            "native 文件名",
        )?;
        #[cfg(windows)]
        if let Some(java_arch) = java_arch.filter(|_| {
            filename
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("dll"))
        }) {
            use std::io::{Cursor, Read};

            has_dll = true;
            let mut header = Vec::new();
            entry
                .take(128 * 1024)
                .read_to_end(&mut header)
                .map_err(|error| format!("读取 Windows 原生库标头失败 {filename}: {error}"))?;
            let machine = crate::java_detect::windows_pe_architecture(&mut Cursor::new(header))
                .ok_or_else(|| format!("无法识别 Windows 原生库架构: {filename}"))?;
            // 归档路径中的架构名不一定可靠，按 DLL 的实际机器类型选择。
            if machine != java_arch && !(machine == "arm64" && java_arch == "aarch64") {
                continue;
            }
            matched_dll = true;
        }
        let destination = natives_dir.join(&filename);
        crate::downloader::fs::ensure_managed_path_safe(&destination)?;
        let output = crate::instance::normalized_path_task_key(&destination);
        if !names.insert(output) {
            return Err(format!("原生库归档含有同名输出，无法安全展开: {filename}"));
        }
        selected.push((index, filename));
    }
    #[cfg(windows)]
    if has_dll && !matched_dll {
        return Err(format!(
            "此版本的原生库缺少 {} DLL，请选用与原生库架构相符的 Java。",
            java_arch.unwrap_or_default()
        ));
    }
    Ok(selected)
}

fn extract_native_files(
    archive: &mut zip::ZipArchive<std::fs::File>,
    natives_dir: &std::path::Path,
    java_arch: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<NativeExtractionFile>, String> {
    use std::io::{Read, Write};

    let selected = select_native_archive_entries(archive, natives_dir, java_arch, cancel)?;

    let mut actual_total = 0u64;
    let mut extracted_files = Vec::new();
    let uncancelled = AtomicBool::new(false);
    let flag = cancel.unwrap_or(&uncancelled);
    let mut buffer = [0u8; 64 * 1024];
    for (index, filename) in selected {
        check_launch_repair_cancel(cancel)?;
        let mut entry = archive
            .by_index(index)
            .map_err(|e| format!("读取 native 文件失败: {}", e))?;
        let entry_size = entry.size();
        let out_path = natives_dir.join(&filename);
        crate::downloader::fs::ensure_managed_path_safe(&out_path)?;
        let tmp_counter = NATIVE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = out_path.with_file_name(format!(
            ".{}.{}.{}.oaoi_native_tmp",
            filename,
            std::process::id(),
            tmp_counter
        ));
        crate::downloader::fs::ensure_managed_path_safe(&tmp_path)?;
        let out = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .map_err(|e| format!("创建 native 临时文件失败: {}", e))?;
        let extracted = (|| {
            let mut out = out;
            let mut hasher = sha1_smol::Sha1::new();
            let mut copied = 0u64;
            // 分块检查取消，在解压时计算摘要，避免再次读取暂存文件。
            loop {
                check_launch_repair_cancel(cancel)?;
                let count = entry.read(&mut buffer).map_err(|error| format!("解压 native 文件失败: {error}"))?;
                if count == 0 { break; }
                actual_total = checked_native_total(actual_total, count as u64, true)?;
                copied += count as u64;
                out.write_all(&buffer[..count]).map_err(|error| format!("写入 native 文件失败: {error}"))?;
                hasher.update(&buffer[..count]);
            }
            if copied != entry_size {
                return Err(format!("native 文件实际大小与归档记录不符: {filename}"));
            }
            out.flush().map_err(|error| format!("写入 native 文件失败: {error}"))?;
            drop(out);
            let sha1 = hasher.digest().to_string();
            if out_path.exists() {
                let identical = launch_file_ok(&out_path, Some(entry_size), Some(&sha1), cancel);
                check_launch_repair_cancel(cancel)?;
                if !identical {
                    return Err(format!("多个原生库归档包含内容不同的同名文件 {filename}"));
                }
                return Ok(None);
            }
            crate::downloader::fs::finalize_part_file_with_cancel(
                &tmp_path, &out_path, Some(entry_size), None, None, flag,
            ).map_err(|error| format!("写入 native 文件失败: {error}"))?;
            Ok(Some(NativeExtractionFile { name: filename, size: entry_size, sha1 }))
        })();
        if !matches!(&extracted, Ok(Some(_))) {
            let _ = std::fs::remove_file(&tmp_path);
        }
        extracted_files.extend(extracted?);
    }
    Ok(extracted_files)
}

fn move_native_directory(
    source: &std::path::Path,
    target: &std::path::Path,
) -> std::io::Result<()> {
    #[cfg(windows)]
    return crate::windows_paths::move_path_to_vacant_name(source, target);
    #[cfg(not(windows))]
    std::fs::rename(source, target)
}

struct NativeArchive<'a> {
    path: PathBuf,
    size: Option<u64>,
    sha1: Option<&'a str>,
}

impl<'a> NativeArchive<'a> {
    fn merge_requirements(&mut self, size: Option<u64>, sha1: Option<&'a str>) -> Result<(), String> {
        if self.size.zip(size).is_some_and(|(a, b)| a != b)
            || self.sha1.zip(sha1).is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
        {
            return Err(format!(
                "同一原生库归档的版本配置互相冲突: {}", self.path.display()
            ));
        }
        // 没有约束的后续声明不能覆盖已经确认的大小或摘要。
        self.size = self.size.or(size);
        self.sha1 = self.sha1.or(sha1);
        Ok(())
    }
}

fn native_directory_exists(path: &Path) -> Result<bool, String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(format!("原生库缓存位置不是目录: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("读取原生库缓存 {} 失败: {error}", path.display())),
    }
}

struct NativePublication {
    journal: PathBuf,
    stage: PathBuf,
    backup: PathBuf,
}

impl NativePublication {
    fn journal(target: &Path) -> Result<PathBuf, String> {
        let name = target.file_name().and_then(|name| name.to_str()).ok_or("缺少原生库目录名")?;
        Ok(target.with_file_name(format!(".{name}.oaoi-native-publish")))
    }

    fn from_token(journal: PathBuf, token: &str) -> Self {
        Self {
            stage: journal.with_file_name(format!(".native-stage-{token}")),
            backup: journal.with_file_name(format!(".native-retired-{token}")),
            journal,
        }
    }

    fn load(journal: PathBuf) -> Result<Option<Self>, String> {
        use std::io::Read;
        crate::downloader::fs::ensure_managed_path_safe(&journal)?;
        match std::fs::symlink_metadata(&journal) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(format!("原生库发布记录不是普通文件: {}", journal.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("读取原生库发布记录失败: {error}")),
        }
        let mut token = String::new();
        std::fs::File::open(&journal)
            .and_then(|file| file.take(33).read_to_string(&mut token))
            .map_err(|error| format!("读取原生库发布记录失败: {error}"))?;
        if !is_native_publish_token(&token) {
            return Err(format!("原生库发布记录无效，已保留: {}", journal.display()));
        }
        Ok(Some(Self::from_token(journal, &token)))
    }

    fn begin(journal: PathBuf) -> Result<Self, String> {
        use std::io::Write;
        let token = format!("{:032x}", rand::random::<u128>());
        let pending = Self::from_token(journal, &token);
        if native_directory_exists(&pending.stage)? || native_directory_exists(&pending.backup)? {
            return Err("原生库暂存目录已经存在".to_string());
        }
        let temporary = pending.journal.with_file_name(format!(".native-publish-{token}.tmp"));
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)
            .map_err(|error| format!("创建原生库发布记录失败: {error}"))?;
        let result = file.write_all(token.as_bytes()).and_then(|()| file.sync_all());
        drop(file);
        let result = result.and_then(|()| move_native_directory(&temporary, &pending.journal));
        if let Err(error) = result {
            let _ = std::fs::remove_file(&temporary);
            return Err(format!("保存原生库发布记录失败: {error}"));
        }
        Ok(pending)
    }

    fn cleanup(&self) -> Result<(), String> {
        for path in [&self.stage, &self.backup] {
            if native_directory_exists(path)? {
                std::fs::remove_dir_all(path)
                    .map_err(|error| format!("清理原生库缓存 {} 失败: {error}", path.display()))?;
            }
        }
        crate::downloader::fs::ensure_managed_path_safe(&self.journal)?;
        std::fs::remove_file(&self.journal).map_err(|error| format!("清理原生库发布记录失败: {error}"))
    }

    fn finish(&self, target: &Path, java_arch: &str, archive_hashes: &[String], cancel: Option<&AtomicBool>) -> Result<bool, String> {
        check_launch_repair_cancel(cancel)?;
        let target_exists = native_directory_exists(target)?;
        let stage_exists = native_directory_exists(&self.stage)?;
        let backup_exists = native_directory_exists(&self.backup)?;
        let mut ready = target_exists && native_manifest_is_ready(target, java_arch, archive_hashes, cancel);
        check_launch_repair_cancel(cancel)?;
        if !ready {
            let stage_ready = stage_exists
                && (!target_exists || !backup_exists)
                && native_manifest_is_ready(&self.stage, java_arch, archive_hashes, cancel);
            check_launch_repair_cancel(cancel)?;
            if stage_ready {
                if target_exists {
                    move_native_directory(target, &self.backup)
                        .map_err(|error| format!("保留上一套原生库失败: {error}"))?;
                }
                if let Err(error) = move_native_directory(&self.stage, target) {
                    if target_exists || backup_exists {
                        move_native_directory(&self.backup, target).map_err(|restore| format!(
                            "发布原生库失败: {error}。恢复旧目录失败: {restore}，已保留 {}", self.backup.display()
                        ))?;
                    }
                    return Err(format!("发布原生库失败: {error}"));
                }
                ready = true;
            } else if !target_exists && backup_exists {
                move_native_directory(&self.backup, target)
                    .map_err(|error| format!("恢复旧原生库目录失败: {error}"))?;
                ready = native_manifest_is_ready(target, java_arch, archive_hashes, cancel);
            }
        }
        check_launch_repair_cancel(cancel)?;
        if let Err(error) = self.cleanup() {
            if !ready {
                return Err(error);
            }
            eprintln!("[launch] 原生库已发布，待下次清理: {error}");
        }
        Ok(ready)
    }
}

fn is_native_publish_token(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn recover_legacy_native_publish(
    target: &Path, java_arch: &str, archive_hashes: &[String], cancel: Option<&AtomicBool>,
) -> Result<bool, String> {
    if native_directory_exists(target)? {
        return Ok(false);
    }
    let parent = target.parent().ok_or("缺少原生库父目录")?;
    for entry in std::fs::read_dir(parent).map_err(|error| format!("扫描原生库暂存目录失败: {error}"))? {
        check_launch_repair_cancel(cancel)?;
        let entry = entry.map_err(|error| format!("读取原生库暂存目录失败: {error}"))?;
        let name = entry.file_name();
        let token = name.to_str().and_then(|name| {
            name.strip_prefix(".native-stage-").or_else(|| name.strip_prefix(".native-retired-"))
        });
        if token.is_some_and(is_native_publish_token)
            && native_manifest_is_ready(&entry.path(), java_arch, archive_hashes, cancel)
        {
            check_launch_repair_cancel(cancel)?;
            // 旧版没有发布记录。只接管与本次归档完全匹配的目录，其余目录留待确认。
            move_native_directory(&entry.path(), target)
                .map_err(|error| format!("接管完整的原生库目录失败: {error}"))?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn native_cache_matches_archive_declarations<'a>(
    natives_dir: &Path,
    java_arch: &str,
    archive_digests: impl IntoIterator<Item = Option<&'a str>>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, String> {
    let Some(hashes) = archive_digests.into_iter()
        .map(|sha1| sha1.filter(|value| sha1_like(value)).map(str::to_ascii_lowercase))
        .collect::<Option<std::collections::BTreeSet<_>>>()
    else {
        return Ok(false);
    };
    // 只复用摘要集合完全一致且发布已完成的对应架构缓存。
    let journal = NativePublication::journal(natives_dir)?;
    if NativePublication::load(journal)?.is_some() {
        return Ok(false);
    }
    Ok(native_manifest_is_ready(
        natives_dir, java_arch, &hashes.into_iter().collect::<Vec<_>>(), cancel,
    ))
}

fn ensure_native_directory(
    natives_dir: &std::path::Path,
    java_arch: &str,
    archive_paths: &[NativeArchive<'_>],
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    check_launch_repair_cancel(cancel)?;
    let journal = NativePublication::journal(natives_dir)?;
    let mut archives = std::collections::BTreeMap::new();
    for archive in archive_paths {
        use std::io::Seek;
        check_launch_repair_cancel(cancel)?;
        let path = &archive.path;
        let mut file = crate::downloader::fs::open_stable_read(path)?;
        let size = file.metadata().map_err(|error| error.to_string())?.len();
        if archive.size.is_some_and(|expected| expected != size) {
            return Err(format!("原生库归档类型或大小不匹配: {}", path.display()));
        }
        let hash = crate::downloader::fs::hash_reader_sha1(&mut file, cancel)?;
        if archive.sha1.is_some_and(|expected| !hash.eq_ignore_ascii_case(expected)) {
            return Err(format!("原生库归档摘要不匹配: {}", path.display()));
        }
        file.rewind().map_err(|error| format!("重新定位原生库 {} 失败: {error}", path.display()))?;
        archives.entry(hash).or_insert((path.as_path(), file));
    }
    let archive_hashes = archives.keys().cloned().collect::<Vec<_>>();
    // 完整的只读缓存可直接使用，重建必须取得目录写锁。
    if NativePublication::load(journal.clone())?.is_none()
        && native_manifest_is_ready(natives_dir, java_arch, &archive_hashes, cancel)
    {
        return Ok(());
    }
    let _directory_guard = crate::downloader::manager::lock_destinations([natives_dir], || check_launch_repair_cancel(cancel))?;
    crate::downloader::fs::prepare_parent(natives_dir)?;
    if let Some(pending) = NativePublication::load(journal.clone())? {
        if pending.finish(natives_dir, java_arch, &archive_hashes, cancel)? {
            return Ok(());
        }
    }
    if native_manifest_is_ready(natives_dir, java_arch, &archive_hashes, cancel) {
        return Ok(());
    }
    if recover_legacy_native_publish(natives_dir, java_arch, &archive_hashes, cancel)? {
        return Ok(());
    }
    check_launch_repair_cancel(cancel)?;
    let pending = NativePublication::begin(journal)?;
    let extraction = write_native_stage(&pending.stage, java_arch, &archive_hashes, archives.into_values(), cancel);
    if let Err(error) = extraction {
        if let Err(cleanup) = pending.cleanup() {
            eprintln!("[launch] 清理原生库暂存目录失败: {cleanup}");
        }
        return Err(error);
    }
    if !pending.finish(natives_dir, java_arch, &archive_hashes, cancel)? {
        return Err("原生库暂存目录发布前校验失败".to_string());
    }
    Ok(())
}

fn write_native_stage<'a>(
    stage: &Path,
    java_arch: &str,
    archive_hashes: &[String],
    archives: impl IntoIterator<Item = (&'a Path, std::fs::File)>,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    std::fs::create_dir(stage).map_err(|error| format!("创建原生库暂存目录失败: {error}"))?;
    let mut files = Vec::new();
    let mut total_size = 0;
    for (path, file) in archives {
        check_launch_repair_cancel(cancel)?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|error| format!("读取原生库 {} 失败: {error}", path.display()))?;
        for file in extract_native_files(&mut archive, stage, cfg!(windows).then_some(java_arch), cancel)? {
            total_size = checked_native_total(total_size, file.size, true)?;
            files.push(file);
        }
        ensure_native_archive_entry_limit(files.len())?;
    }
    check_launch_repair_cancel(cancel)?;
    let manifest = NativeExtractionManifest {
        revision: NATIVE_EXTRACTION_REVISION,
        java_arch: java_arch.to_string(),
        archives: archive_hashes.to_vec(),
        files,
    };
    let marker = std::fs::OpenOptions::new().create_new(true).write(true)
        .open(stage.join(NATIVE_MANIFEST_NAME))
        .map_err(|error| format!("创建原生库清单失败: {error}"))?;
    serde_json::to_writer(&marker, &manifest)
        .map_err(|error| format!("写入原生库清单失败: {error}"))?;
    marker.sync_all().map_err(|error| format!("同步原生库清单失败: {error}"))?;
    Ok(())
}

fn append_metadata_jvm_value(
    value: &serde_json::Value,
    args: &mut Vec<String>,
    derived_classpath_indices: &mut Vec<usize>,
    expecting_classpath: &mut bool,
    replace_vars: &impl Fn(&str) -> String,
) {
    let mut append = |source: &str| {
        // 参数和值可能分属两个元数据条目。主类前统一追加启动器生成的类路径。
        if std::mem::take(expecting_classpath) && !source.starts_with('-') {
            return;
        }
        if matches!(source, "-cp" | "-classpath" | "--class-path") {
            *expecting_classpath = true;
            return;
        }
        if source == "${classpath}" || source.starts_with("--class-path=") {
            return;
        }
        if source.contains("${classpath}") {
            // 嵌入属性的类路径仍须保留，并交给长命令处理记录实际参数位置。
            derived_classpath_indices.push(args.len());
        }
        args.push(replace_vars(source));
    };
    if let Some(source) = value.as_str() {
        append(source);
    } else if let Some(values) = value.as_array() {
        for value in values {
            if let Some(source) = value.as_str() {
                append(source);
            }
        }
    }
}

#[tauri::command]
pub async fn launch_minecraft(
    app_handle: tauri::AppHandle,
    options: LaunchOptions,
) -> Result<LaunchResult, LaunchError> {
    let handle = app_handle.clone();
    tokio::task::spawn_blocking(move || do_launch_minecraft(options, handle))
        .await
        .map_err(|e| format!("启动线程失败: {}", e))?
}

fn prepare_version_directory_for_launch(
    game_dir: &std::path::Path,
    version_name: &str,
) -> Result<std::path::PathBuf, String> {
    let ver_dir = version_dir(game_dir, version_name);
    validate_java_classpath_path(game_dir, "游戏目录")?;
    validate_java_classpath_path(&ver_dir, "版本目录")?;
    if !ver_dir.is_dir() {
        return Err(format!("版本 {} 未安装", version_name));
    }
    crate::instance::ensure_instance_published(&ver_dir)?;
    // 调用方持有 Mod 事务锁；恢复失败必须阻止启动，避免加载崩溃遗留的半更新文件。
    crate::mod_update::recover_uncommitted_mod_update_transaction_before_launch(
        game_dir,
        version_name,
        &ver_dir.join("mods"),
    )?;
    Ok(ver_dir)
}

fn create_launch_log(path: &std::path::Path) -> Result<std::fs::File, String> {
    use crate::downloader::fs;

    fs::ensure_managed_path_safe(path).map_err(|error| format!("启动日志路径不安全: {}", error))?;
    let temporary = path.with_extension(format!("oaoi-log-{:032x}.tmp", rand::random::<u128>()));
    let log = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("创建启动日志失败: {error}"))?;
    // 替换目录项而不是截断旧文件，已有硬链接的其余文件仍保留原内容。
    if let Err(error) = fs::replace_file_atomically(&temporary, path) {
        drop(log);
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("发布启动日志失败: {error}"));
    }
    Ok(log)
}

fn write_initial_options_file(path: &std::path::Path, lang: &str) -> Result<(), String> {
    use std::io::Write;
    crate::downloader::fs::ensure_managed_path_safe(path)
        .map_err(|error| format!("游戏配置路径不安全: {}", error))?;
    // 首次创建不覆盖已有配置，也避免检查后新增的文件被截断。
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => return Err(format!("创建游戏语言配置失败: {}", error)),
    };
    file.write_all(format!("lang:{}\n", lang).as_bytes())
        .map_err(|error| format!("写入游戏语言配置失败: {}", error))
}

fn do_launch_minecraft(
    options: LaunchOptions,
    app_handle: tauri::AppHandle,
) -> Result<LaunchResult, LaunchError> {
    let backend_started = Instant::now();
    options.ensure_online_access_current()?;
    crate::offline_policy::ensure_launch_allowed(
        options.access_token.as_deref(),
        options.uuid.as_deref(),
        options.online_account_access_token.as_deref(),
        options.online_account_uuid.as_deref(),
    )?;

    if options.memory_mb < 512 {
        return Err("游戏内存不能低于 512 MB".into());
    }
    let system_memory = crate::java_detect::get_system_memory();
    if system_memory >= 512 && u64::from(options.memory_mb) > system_memory {
        return Err(format!("游戏内存不能超过当前物理内存 {} MB", system_memory).into());
    }

    let game_dir = resolve_game_dir(&options.game_dir);
    validate_java_classpath_path(&game_dir, "游戏目录")?;
    let version_name = safe_path_name(&options.version_name, "版本名")?;
    validate_java_classpath_path(&version_dir(&game_dir, &version_name), "版本目录")?;
    if !game_dir.exists() {
        return Err("游戏目录不存在".into());
    }
    if options
        .access_token
        .as_deref()
        .is_none_or(|token| matches!(token.trim(), "" | "0"))
    {
        validate_offline_player_name(&options.player_name)?;
    }
    let offline_skin_lookup = if options.access_token.is_none() && options.uuid.is_none() {
        Some(begin_offline_skin_lookup(&options.player_name))
    } else {
        None
    };

    let launch_activity = crate::instance::begin_file_task()?;
    if is_instance_running(&options.game_dir, &version_name)? {
        return Err(format!("版本 {} 已在运行，请勿重复启动", version_name).into());
    }
    let mutation_lock = crate::mod_manager::mod_mutation_lock(&options.game_dir, &version_name)?;
    let launch_guard = match mutation_lock.try_lock() {
        Ok(guard) => guard,
        Err(crate::transaction_lock::LockError::Busy) => {
            return Err("该实例正在执行文件操作，请等当前任务完成后再启动。".to_string().into());
        }
        Err(crate::transaction_lock::LockError::Failed(error)) => return Err(error.into()),
    };
    // 固定选中的实例目录，直到 Java 进程登记完成。
    let selected_directory = crate::mod_update::hold_instance_directory(
        &version_dir(&game_dir, &version_name), &options.expected_instance_identity,
    )?;
    let mut running_registration = reserve_instance_launch(&options.game_dir, &version_name)?;
    let ver_dir = prepare_version_directory_for_launch(&game_dir, &version_name)?;
    #[cfg(windows)]
    arguments::clean_stale_launch_files(&ver_dir);

    #[cfg(windows)]
    let managed_java = crate::java_detect::hold_managed_java_for_launch(
        &options.game_dir, Path::new(&options.java_path),
    )?;
    #[cfg(windows)]
    let java_path = match &managed_java {
        Some((path, _guard)) => path.to_str().ok_or("受管 Java 路径不是有效的 UTF-8")?,
        None => options.java_path.as_str(),
    };
    #[cfg(not(windows))]
    let java_path = options.java_path.as_str();
    #[cfg(windows)]
    let java_arch = crate::java_detect::java_executable_architecture(Path::new(java_path))
        .ok_or_else(|| format!("无法识别所选 Java 的处理器架构: {java_path}"))?;
    #[cfg(not(windows))]
    let java_arch = std::env::consts::ARCH;

    // 合并继承链时按选中的 Java 过滤库，不能按启动器自身架构取舍。
    let merged_version = load_merged_version_json_for_launch(&game_dir, &version_name, java_arch)?;
    let json = merged_version.json;
    let (loader_type, _) = detect_loader(&json, &version_name);
    let main_class = version_main_class(&json)?;
    let client_jar_dir = version_dir(&game_dir, &merged_version.jar_version);
    let client_jar_path = version_jar_path(&client_jar_dir, &merged_version.jar_version);
    validate_java_classpath_path(&client_jar_path, "版本 JAR 路径")?;
    crate::downloader::fs::ensure_managed_path_safe(&client_jar_path)?;
    let client_download = read_launch_client_download(&game_dir, &merged_version.jar_version)?;
    // 标准游戏与 Loader 需要客户端；仍允许自带主类、仅用依赖库的独立配置启动。
    let require_client_jar = client_download.is_some()
        || json["jar"].is_string()
        || merged_version.jar_version != version_name
        || main_class.starts_with("net.minecraft.client.")
        || main_class == "com.mojang.minecraft.Minecraft"
        || (loader_type != "vanilla" && json["clientVersion"].is_string());
    // 各文件修复阶段共用同一个取消任务，登记后再上报进度。
    let repair = LaunchRepairRegistration::start(options.launch_task_id.as_deref())?;
    let cancel_name = repair.as_ref().map(|repair| repair.key.as_str());
    let cancel = repair.as_ref().map(|repair| repair.flag.as_ref());
    let mut repair_progress = LaunchRepairProgress {
        app: app_handle.clone(),
        name: version_name.clone(),
        task_id: options.launch_task_id.clone(),
        cancellable: repair.is_some(),
    };
    repair_progress.emit("repair", 0, 0, "正在检查游戏文件...");
    let required_files_started = Instant::now();
    let PreparedLaunchFiles {
        logging_argument,
        virtual_assets,
        background_assets,
    } = launch_repair_result(
        repair_required_launch_files(
            &repair_progress,
            cancel_name,
            cancel,
            &game_dir,
            &ver_dir,
            &client_jar_path,
            client_download.as_ref(),
            require_client_jar,
            &json,
            options.full_repair,
        ),
        cancel,
    )?;
    let required_files_ms = required_files_started.elapsed().as_millis();

    let asset_index = json["assetIndex"]["id"].as_str().unwrap_or("legacy");
    let assets_root = assets_dir(&game_dir);

    let libs_dir = libraries_dir(&game_dir);
    let libraries_started = Instant::now();
    let mut classpath = Vec::new();
    let mut seen_keys: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (dedup_key, path) in launch_repair_result(prepare_launch_libraries(
        &repair_progress,
        cancel_name,
        cancel,
        &game_dir,
        &json,
        java_arch,
        &loader_type,
    ), cancel)? {
        let path = path.to_string_lossy().to_string();
        if !dedup_key.is_empty() {
            if let Some(&index) = seen_keys.get(&dedup_key) {
                classpath[index] = path;
            } else {
                seen_keys.insert(dedup_key, classpath.len());
                classpath.push(path);
            }
        } else {
            classpath.push(path);
        }
    }

    if client_jar_path.is_file() {
        classpath.push(client_jar_path.to_string_lossy().to_string());
    }

    let total_libs = json["libraries"].as_array().map(|a| a.len()).unwrap_or(0);
    if classpath.is_empty() {
        return Err(format!(
            "未找到任何库文件！\n版本 JSON 中有 {} 个库，但 libraries 目录 ({}) 中没有对应的 jar 文件。\n请确保游戏文件完整。",
            total_libs,
            libs_dir.to_string_lossy()
        ).into());
    }

    let libraries_ms = libraries_started.elapsed().as_millis();
    let natives_started = Instant::now();
    // 按 JVM 架构隔离，只有完整的归档集合会替换已发布的原生库目录。
    let natives_dir = version_natives_dir(&ver_dir, &version_name)
        .join(format!("{java_arch}-v{NATIVE_EXTRACTION_REVISION}"));
    repair_progress.emit("natives", 0, 0, "正在检查原生库...");
    let mut archive_claims = std::collections::BTreeMap::<
        String,
        (NativeArchive<'_>, &serde_json::Value, crate::installer::NativeLibrary<'_>),
    >::new();
    if let Some(libs) = json["libraries"].as_array() {
        for lib in libs {
            launch_repair_result(check_launch_repair_cancel(cancel), cancel)?;
            let Some(native) = native_library_for_java_arch(lib, java_arch) else {
                continue;
            };
            let native_rel_path = safe_maven_path(&native.path)
                .map_err(|e| format!("非法 native 路径 {}: {}", native.path, e))?;
            let native_jar_path = libs_dir.join(&native_rel_path);
            crate::downloader::fs::ensure_managed_path_safe(&native_jar_path)?;
            let native_size = native.artifact.and_then(|value| value["size"].as_u64());
            let sha1 = native.artifact.and_then(|value| value["sha1"].as_str())
                .map(str::trim).filter(|value| !value.is_empty());
            if sha1.is_some_and(|value| !sha1_like(value)) {
                return Err(format!("原生库归档的 SHA-1 无效: {}", native.path).into());
            }
            let archive_key = crate::instance::normalized_path_task_key(&native_jar_path);
            if let Some((archive, from_library, from_native)) = archive_claims.get_mut(&archive_key) {
                let prefer_new_source = archive.sha1.is_none()
                    && (sha1.is_some() || (archive.size.is_none() && native_size.is_some()));
                archive.merge_requirements(native_size, sha1)?;
                if prefer_new_source {
                    *from_library = lib;
                    *from_native = native;
                }
            } else {
                archive_claims.insert(archive_key, (
                    NativeArchive { path: native_jar_path, size: native_size, sha1 },
                    lib,
                    native,
                ));
            }
        }
    }
    let cached_natives_ready = !options.full_repair && launch_repair_result(
        native_cache_matches_archive_declarations(
            &natives_dir, java_arch, archive_claims.values().map(|(archive, _, _)| archive.sha1), cancel,
        ), cancel,
    )?;
    if !cached_natives_ready {
        let mut native_archives = Vec::with_capacity(archive_claims.len());
        let http = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(60))
            .user_agent("OAOI-Launcher/1.0")
            .build()
            .map_err(|e| format!("创建 native 下载客户端失败: {}", e))?;
        for (archive, lib, native) in archive_claims.into_values() {
            if !launch_repair_result(
                reuse_launch_jar_replacement(&archive.path, archive.size, archive.sha1, cancel), cancel,
            )? && launch_jar_needs_repair(&archive.path, archive.size, archive.sha1, cancel) {
                launch_repair_result(check_launch_repair_cancel(cancel), cancel)?;
                let url = launch_library_download_url(
                    lib,
                    native.artifact,
                    &native.path,
                    &loader_type,
                    true,
                )
                .ok_or_else(|| format!("缺少 native 库下载地址: {}", native.path))?;
                eprintln!("[launch] 下载 native: {}", url);
                repair_progress.emit_repair("natives", 0, 0, "启动前修复原生库...");
                let downloaded = download_file_if_needed_cancelable(
                    &http,
                    &url,
                    &archive.path,
                    archive.sha1,
                    archive.size,
                    true,
                    cancel_name,
                ).map_err(|error| format!("下载 native 失败: {url} -> {error}"));
                launch_repair_result(downloaded, cancel)?;
            }
            native_archives.push(archive);
        }
        launch_repair_result(ensure_native_directory(&natives_dir, java_arch, &native_archives, cancel), cancel)?;
    }
    let natives_ms = natives_started.elapsed().as_millis();
    if let Some(key) = cancel_name {
        // 与取消共用任务锁，已接受的取消必须阻止创建 Java 进程。
        launch_repair_result(crate::instance::begin_install_commit(key), cancel)?;
    }
    repair_progress.cancellable = false;
    repair_progress.emit("repair", 1, 1, "游戏文件检查完成");
    drop(repair);

    let options_file = ver_dir.join("options.txt");
    crate::downloader::fs::ensure_managed_path_safe(&options_file)
        .map_err(|error| format!("游戏配置路径不安全: {}", error))?;
    if !options_file.exists() {
        let sys_lang = {
            #[cfg(windows)]
            {
                extern "system" {
                    fn GetUserDefaultLocaleName(lpLocaleName: *mut u16, cchLocaleName: i32) -> i32;
                }
                let mut buf = [0u16; 85];
                let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), 85) };
                if len > 0 {
                    String::from_utf16_lossy(&buf[..((len - 1) as usize)])
                } else {
                    String::new()
                }
            }
            #[cfg(not(windows))]
            {
                String::new()
            }
        };
        let mc_lang = match sys_lang.to_lowercase().as_str() {
            "zh-cn" => "zh_cn",
            "zh-tw" | "zh-hk" => "zh_tw",
            "ja-jp" => "ja_jp",
            "ko-kr" => "ko_kr",
            "ru-ru" => "ru_ru",
            "de-de" => "de_de",
            "fr-fr" => "fr_fr",
            "es-es" => "es_es",
            "pt-br" => "pt_br",
            _ => "en_us",
        };
        if let Err(error) = write_initial_options_file(&options_file, mc_lang) {
            eprintln!("[launch] 无法设置默认语言: {error}");
            repair_progress.emit("warning", 0, 0, "无法写入默认游戏语言，将使用游戏自己的设置。");
        }
    }

    // 只接收已经完成的后台结果；网络尚未返回时立即使用缓存或默认离线身份。
    let (launch_uuid, offline_skin_profile) = resolve_launch_identity(
        &options.player_name,
        options.uuid.as_deref(),
        offline_skin_lookup,
    );
    let user_properties = offline_skin_profile
        .as_ref()
        .map(|profile| profile.user_properties.clone())
        .unwrap_or_else(|| "{}".to_string());
    if offline_skin_profile.is_some() {
        eprintln!(
            "[launch] offline skin profile resolved for {}",
            options.player_name
        );
    }

    let xms = std::cmp::max(512, (options.memory_mb as f32 * 0.75) as u32);
    let mut args: Vec<String> = vec![
        format!("-Xmx{}m", options.memory_mb),
        format!("-Xms{}m", xms),
        format!("-Djava.library.path={}", natives_dir.to_string_lossy()),
        "-Dlog4j2.formatMsgNoLookups=true".to_string(),
    ];

    // 自定义 JVM 参数可能包含凭据，不输出原文。
    let custom_jvm_start = args.len();
    if let Some(custom) = options.custom_jvm_args.as_deref() {
        args.extend(split_command_args(custom.trim(), false)?);
    }
    let custom_jvm_indices = custom_jvm_start..args.len();

    let classpath_str = classpath.join(";");
    let mut derived_classpath_indices = Vec::new();

    if let Some(jvm_args) = json["arguments"]["jvm"].as_array() {
        let libs_dir_str = libs_dir.to_string_lossy().replace('/', "\\");
        let natives_dir_str = natives_dir.to_string_lossy().replace('/', "\\");
        let metadata_classpath = classpath_str.replace('/', "\\");
        // 继承或显式引用 JAR 时，排除列表必须使用实际客户端文件名。
        let primary_jar_name = client_jar_path
            .file_name()
            .ok_or("版本 JAR 路径缺少文件名")?
            .to_string_lossy();

        // 只规范启动器提供的路径值，保留版本参数里的 URL 和其他字面内容。
        let replace_vars = |s: &str| {
            s
                .replace("${natives_directory}", &natives_dir_str)
                .replace("${library_directory}", &libs_dir_str)
                .replace("${launcher_name}", "oaoi")
                .replace("${launcher_version}", "1.0")
                .replace("${classpath}", &metadata_classpath)
                .replace("${classpath_separator}", ";")
                .replace("${version_name}", &version_name)
                .replace("${primary_jar_name}", &primary_jar_name)
        };

        let mut expecting_classpath = false;
        for arg in jvm_args {
            if arg.is_string() {
                append_metadata_jvm_value(
                    arg,
                    &mut args,
                    &mut derived_classpath_indices,
                    &mut expecting_classpath,
                    &replace_vars,
                );
            } else if arg.is_object() && version_rules_allowed(arg.get("rules"), java_arch) {
                append_metadata_jvm_value(
                    &arg["value"],
                    &mut args,
                    &mut derived_classpath_indices,
                    &mut expecting_classpath,
                    &replace_vars,
                );
            }
        }
    }

    // 合并元数据保留继承版本的官方日志配置，并使其覆盖旧的自定义同名属性。
    if let Some(argument) = logging_argument {
        args.push(argument);
    }

    if (loader_type == "forge" || loader_type == "neoforge")
        && !args.iter().any(|a| a.starts_with("-DlibraryDirectory"))
    {
        args.push(format!("-DlibraryDirectory={}", libs_dir.to_string_lossy()));
    }

    let has_legacy_args = json["minecraftArguments"].as_str().is_some();
    #[cfg(windows)]
    let classpath_arg_index = args.len() + 1;

    if has_legacy_args {
        // 旧版模板已包含基础参数，避免重复传入 --gameDir。
        args.extend([
            "-cp".to_string(),
            classpath_str.clone(),
            main_class.to_string(),
        ]);
        let mc_args_str = json["minecraftArguments"].as_str().unwrap();
        let legacy_assets =
            virtual_assets.unwrap_or_else(|| assets_root.join("virtual").join("legacy"));
        let access_token = options.access_token.as_deref().unwrap_or("0");
        let auth_session = legacy_auth_session(options.access_token.as_deref(), &launch_uuid);
        args.extend(expand_legacy_game_arguments(
            mc_args_str,
            &[
                ("${auth_player_name}", &options.player_name),
                ("${version_name}", &version_name),
                ("${game_directory}", &ver_dir.to_string_lossy()),
                ("${assets_root}", &assets_root.to_string_lossy()),
                ("${game_assets}", &legacy_assets.to_string_lossy()),
                ("${assets_index_name}", asset_index),
                ("${auth_uuid}", &launch_uuid),
                ("${auth_access_token}", access_token),
                ("${auth_session}", &auth_session),
                ("${access_token}", access_token),
                (
                    "${user_type}",
                    if options.access_token.is_some() {
                        "msa"
                    } else {
                        "legacy"
                    },
                ),
                ("${version_type}", "release"),
                ("${user_properties}", &user_properties),
            ],
        )?);
    } else {
        args.extend([
            "-cp".to_string(),
            classpath_str.clone(),
            main_class.to_string(),
            "--username".to_string(),
            options.player_name.clone(),
            "--version".to_string(),
            version_name.clone(),
            "--gameDir".to_string(),
            ver_dir.to_string_lossy().to_string(),
            "--assetsDir".to_string(),
            assets_root.to_string_lossy().to_string(),
            "--assetIndex".to_string(),
            asset_index.to_string(),
            "--uuid".to_string(),
            launch_uuid.clone(),
            "--accessToken".to_string(),
            options.access_token.clone().unwrap_or("0".to_string()),
            "--userType".to_string(),
            if options.access_token.is_some() {
                "msa".to_string()
            } else {
                "legacy".to_string()
            },
            "--versionType".to_string(),
            "release".to_string(),
        ]);

        if let Some(game_args) = json["arguments"]["game"].as_array() {
            append_extra_game_arguments(&mut args, game_args, java_arch, &user_properties);
        }
        let mut i = 0;
        while i < args.len() {
            if args[i] == "--userProperties" {
                let needs_value = args
                    .get(i + 1)
                    .map(|next| next.starts_with("--"))
                    .unwrap_or(true);
                if needs_value {
                    args.insert(i + 1, user_properties.clone());
                    i += 1;
                }
            }
            i += 1;
        }
    }

    if let Some(ip) = &options.server_ip {
        if !ip.is_empty() {
            args.push("--server".to_string());
            args.push(ip.clone());
            args.push("--port".to_string());
            args.push(options.server_port.unwrap_or(25565).to_string());
        }
    }

    let mods_dir = ver_dir.join("mods");
    std::fs::create_dir_all(&mods_dir).map_err(|error| format!("创建 Mod 目录失败: {}", error))?;

    eprintln!("\n[launch] ===== 启动命令 =====");
    eprintln!("[launch] Java: {java_path}");
    eprintln!("[launch] MainClass: {}", main_class);
    eprintln!("[launch] Classpath entries: {}", classpath.len());
    for i in 0..args.len() {
        if custom_jvm_indices.contains(&i) {
            continue;
        }
        let redacted = redact_launch_argument(&args, i, options.access_token.as_deref());
        if redacted.len() > 200 {
            eprintln!(
                "[launch] arg[{}]: {}",
                i,
                launch_log_preview(&redacted, 200)
            );
        } else {
            eprintln!("[launch] arg[{}]: {}", i, redacted);
        }
    }
    eprintln!("[launch] ===== END =====\n");

    // 使用无控制台窗口的 java.exe，将 JVM 错误写入日志。
    #[cfg(windows)]
    let prepared_arguments = arguments::prepare_launch_arguments(
        java_path,
        &args,
        classpath_arg_index,
        &derived_classpath_indices,
        &ver_dir,
    )?;
    #[cfg(windows)]
    let args = &prepared_arguments.args;

    let log_path = ver_dir.join("launch_output.log");
    let log = create_launch_log(&log_path).map(|file| (log_path, file)).or_else(|error| {
        eprintln!("[launch] 主诊断日志无法写入: {error}");
        let fallback = ver_dir.join("launch_output.fallback.log");
        create_launch_log(&fallback).map(|file| (fallback, file))
    });
    let (log_path, log_file) = match log {
        Ok((path, file)) => (Some(path), Some(file)),
        Err(error) => {
            eprintln!("[launch] 备用诊断日志无法写入: {error}");
            repair_progress.emit("warning", 0, 0, "无法保存本次 JVM 诊断日志，仍会尝试启动游戏。");
            (None, None)
        }
    };
    if let Some(mut log_file) = log_file.as_ref() {
        // 在 JVM 接管日志前只记录分段耗时，不写入账号、路径或启动参数。
        let timing = serde_json::json!({
            "frontend": options.startup_timing,
            "required_files": required_files_ms,
            "libraries": libraries_ms,
            "natives": natives_ms,
            "backend_before_spawn": backend_started.elapsed().as_millis(),
        });
        let _ = writeln!(log_file, "[OAOI] startup_ms {timing}");
    }
    let stderr_file = log_file.as_ref().and_then(|file| file.try_clone().ok());

    let mut cmd = std::process::Command::new(java_path);
    cmd.args(args.iter())
        .current_dir(&ver_dir)
        .stdout(
            log_file
                .map(std::process::Stdio::from)
                .unwrap_or_else(std::process::Stdio::null),
        )
        .stderr(
            stderr_file
                .map(|f| std::process::Stdio::from(f))
                .unwrap_or(std::process::Stdio::null()),
        )
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    // 先读取旧日志基线，把登记为正在启动与创建 Java 的间隔缩到最短。
    let log_baseline = LaunchLogBaseline::capture(&ver_dir);
    let (exit_sender, exit_receiver) = std::sync::mpsc::channel::<GameExitObservation>();
    let observer_app = app_handle.clone();
    // 先创建退出观察线程，创建失败时停止启动游戏。
    std::thread::Builder::new()
        .name("minecraft-exit-observer".to_string())
        .spawn(move || {
            if let Ok(observation) = exit_receiver.recv() {
                observation.run(&observer_app);
            }
        })
        .map_err(|error| format!("创建游戏退出观察线程失败: {error}"))?;
    running_registration.prepare_spawn()?;
    // 补全文件可能耗时很久。令牌过期时结束本次登记，前端可用同一账号重新提交。
    if let Err(error) = options.ensure_online_access_current() {
        running_registration.cancel_spawn();
        return Err(error);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            running_registration.cancel_spawn();
            return Err(format!("启动游戏失败: {}", err).into());
        }
    };

    let pid = child.id();
    if let Err(error) = running_registration.attach_process(&child) {
        // 只有确认子进程退出后才能清理启动中记录，等待失败时继续保留保护。
        let stopped = matches!(child.try_wait(), Ok(Some(_)))
            || (child.kill().is_ok() && child.wait().is_ok());
        if stopped {
            running_registration.cancel_spawn();
        } else {
            let observation = GameExitObservation {
                child,
                running_registration,
                #[cfg(windows)]
                _prepared_arguments: prepared_arguments,
                observer: None,
            };
            if let Err(error) = exit_sender.send(observation) {
                error.0.run(&app_handle);
            }
        }
        return Err(error.into());
    }
    // 进程登记后由运行租约保护实例，可释放文件事务锁。
    #[cfg(windows)]
    drop(managed_java);
    drop(selected_directory);
    drop(launch_guard);
    drop(launch_activity);
    let launch_task_id = options.launch_task_id;
    let _ = app_handle.emit(
        "launch-window-waiting",
        serde_json::json!({
            "version": version_name,
            "pid": pid,
            "launch_task_id": launch_task_id,
            "timeout_seconds": LAUNCH_WINDOW_WAIT_TIMEOUT.as_secs()
        }),
    );
    let observer = GameExitObserver {
        version: version_name.clone(),
        launch_task_id: launch_task_id.clone(),
        access_token: options.access_token,
        log_path,
        ver_dir,
        log_baseline,
    };
    let window_result = wait_for_game_window(&mut child, pid, &observer);
    if matches!(&window_result, Ok(None)) {
        let _ = app_handle.emit(
            "launch-window-ready",
            serde_json::json!({
                "version": version_name,
                "pid": pid,
                "launch_task_id": launch_task_id
            }),
        );
    }

    let cp_len = classpath.len();
    let exit_code = finish_game_window_wait(child, window_result, move |child| {
        // 窗口超时仍保留同一套退出观察，以及运行登记和长命令参数文件的生命周期。
        let observation = GameExitObservation {
            child,
            running_registration,
            #[cfg(windows)]
            _prepared_arguments: prepared_arguments,
            observer: Some(observer),
        };
        if let Err(error) = exit_sender.send(observation) {
            error.0.run(&app_handle);
        }
    })?;

    if let Some(exit_code) = exit_code {
        return Ok(LaunchResult::Exited {
            kind: "game-exited",
            exit_code,
        });
    }

    if let Some(repair) = background_assets {
        repair.start();
    }

    Ok(LaunchResult::Started(format!(
        "游戏已启动 (PID: {}), 版本: {}, 库: {}/{}",
        pid, version_name, cp_len, total_libs
    )))
}

fn finish_game_window_wait(
    child: std::process::Child,
    window_result: Result<Option<i32>, LaunchError>,
    start_observer: impl FnOnce(std::process::Child),
) -> Result<Option<i32>, LaunchError> {
    // 已同步确认退出时，释放运行登记即可，无需再次发送退出事件。
    if !matches!(&window_result, Ok(Some(_)) | Err(LaunchError::Crash { .. })) {
        start_observer(child);
    }
    window_result
}

struct GameExitObservation {
    child: std::process::Child,
    running_registration: RunningGameRegistration,
    #[cfg(windows)]
    _prepared_arguments: arguments::PreparedLaunchArguments,
    observer: Option<GameExitObserver>,
}

impl GameExitObservation {
    fn run(mut self, app: &tauri::AppHandle) {
        if let Some(observer) = self.observer {
            match observer.wait(self.child) {
                Ok((event, payload)) => {
                    drop(self.running_registration);
                    #[cfg(windows)]
                    drop(self._prepared_arguments);
                    let _ = app.emit(event, payload);
                }
                Err(error) => eprintln!("[launch] 等待进程出错: {error}"),
            }
        } else if self.child.wait().is_ok() {
            // 登记结果未知时保留进程保护，直到能确认已经退出。
            self.running_registration.cancel_spawn();
        }
    }
}

struct GameExitObserver {
    version: String,
    launch_task_id: Option<String>,
    access_token: Option<String>,
    log_path: Option<PathBuf>,
    ver_dir: std::path::PathBuf,
    log_baseline: LaunchLogBaseline,
}

impl GameExitObserver {
    fn classify_exit(&self, status: std::process::ExitStatus) -> Result<i32, LaunchCrash> {
        let exit_code = status.code().unwrap_or(-1);
        let runtime_logs = self.log_baseline.runtime_log(self.log_path.as_deref(), &self.ver_dir);
        let crash_report = read_latest_new_crash_report(&self.ver_dir, &self.log_baseline.crash_reports);
        let crash_detected = !crash_report.is_empty()
            || runtime_logs.iter().any(|log| has_runtime_crash_marker(log));
        // 有本次客户端关闭记录时，允许游戏用普通应用退出码结束。原生异常仍保留诊断。
        let orderly_shutdown = status.success()
            || ((1..=255).contains(&exit_code)
                && runtime_logs.iter().any(|log| has_client_shutdown_log(log))
                && !runtime_logs.iter().any(|log| has_logged_process_error(log)));

        if crash_detected || !orderly_shutdown {
            Err(self.crash(exit_code, runtime_logs, crash_report))
        } else {
            Ok(exit_code)
        }
    }

    fn crash(
        &self,
        exit_code: i32,
        mut runtime_logs: [String; 3],
        mut crash_report: String,
    ) -> LaunchCrash {
        // Java 和 Mod 记录参数的格式不固定。诊断与事件共用已经移除本次凭据的日志。
        if let Some(token) = active_launch_token(self.access_token.as_deref()) {
            for log in runtime_logs.iter_mut().chain(std::iter::once(&mut crash_report)) {
                if log.contains(token) {
                    *log = log.replace(token, "[已脱敏]");
                }
            }
        }
        let combined_log = runtime_logs.join("\n");
        let diagnosis = if crash_report.is_empty() {
            analyze_crash_log(&combined_log, exit_code)
        } else {
            analyze_crash_log(&format!("{}\n{}", combined_log, crash_report), exit_code)
        };
        LaunchCrash {
            version: self.version.clone(),
            launch_task_id: self.launch_task_id.clone(),
            exit_code,
            diagnosis,
            log_tail: crash_log_tail(&runtime_logs),
            crash_report,
        }
    }

    fn wait(
        self,
        mut child: std::process::Child,
    ) -> Result<(&'static str, serde_json::Value), String> {
        let status = child.wait().map_err(|error| error.to_string())?;
        match self.classify_exit(status) {
            Err(report) => Ok((
                "game-crashed",
                serde_json::to_value(report).map_err(|error| error.to_string())?,
            )),
            Ok(exit_code) => Ok((
                "game-exited",
                serde_json::json!({
                    "version": self.version,
                    "launch_task_id": self.launch_task_id,
                    "exit_code": exit_code
                }),
            )),
        }
    }
}

const MAX_DIAGNOSTIC_LOG_BYTES: u64 = 1024 * 1024;
const MAX_CRASH_REPORT_CONTENT_BASELINES: usize = 16;

fn open_diagnostic_log(path: &std::path::Path) -> Option<std::fs::File> {
    crate::downloader::fs::ensure_managed_path_safe(path).ok()?;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 如果检查后文件被替换，也只打开重解析点本身。
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    if !metadata.is_file() {
        return None;
    }
    crate::downloader::fs::ensure_managed_path_safe(path).ok()?;
    Some(file)
}

struct LogFileStamp {
    len: u64,
    tail_length: usize,
    tail_sha1: [u8; 20],
}

#[derive(Default)]
struct LogFileBaseline {
    previous: Option<LogFileStamp>,
}

impl LogFileBaseline {
    fn capture(path: &std::path::Path) -> Self {
        use std::io::{Read, Seek, SeekFrom};
        let previous = (|| {
            let mut file = open_diagnostic_log(path)?;
            let len = file.metadata().ok()?.len();
            let tail_length = len.min(MAX_DIAGNOSTIC_LOG_BYTES) as usize;
            file.seek(SeekFrom::Start(len - tail_length as u64)).ok()?;
            let mut tail = vec![0; tail_length];
            file.read_exact(&mut tail).ok()?;
            let mut hasher = sha1_smol::Sha1::new();
            hasher.update(&tail);
            // 只保留日志尾部的摘要，降低历史报告占用的内存。
            Some(LogFileStamp {
                len,
                tail_length,
                tail_sha1: hasher.digest().bytes(),
            })
        })();
        Self { previous }
    }

    fn new_tail(&self, path: &std::path::Path, max_lines: usize) -> String {
        use std::io::{Read, Seek, SeekFrom};
        let Some(mut file) = open_diagnostic_log(path) else {
            return String::new();
        };
        let mut start = 0;
        if let Some(old) = &self.previous {
            if file
                .metadata()
                .is_ok_and(|metadata| metadata.len() >= old.len)
                && file
                    .seek(SeekFrom::Start(old.len - old.tail_length as u64))
                    .is_ok()
            {
                let mut boundary = vec![0; old.tail_length];
                if file.read_exact(&mut boundary).is_ok() {
                    let mut hasher = sha1_smol::Sha1::new();
                    hasher.update(&boundary);
                    if hasher.digest().bytes() == old.tail_sha1 {
                        start = old.len;
                    }
                }
            }
        }
        read_file_tail_lines(&mut file, max_lines, start)
    }
}

struct CrashReportStamp {
    modified: std::time::SystemTime,
    len: u64,
    content: Option<LogFileBaseline>,
}

fn crash_report_files(
    ver_dir: &std::path::Path,
) -> Option<impl Iterator<Item = (std::path::PathBuf, std::time::SystemTime, u64)>> {
    let reports_dir = ver_dir.join("crash-reports");
    crate::downloader::fs::ensure_managed_path_safe(&reports_dir).ok()?;
    Some(
        std::fs::read_dir(reports_dir)
            .ok()?
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !path.extension().is_some_and(|extension| extension == "txt") {
                    return None;
                }
                let metadata = entry.metadata().ok()?;
                if !metadata.is_file() {
                    return None;
                }
                Some((path, metadata.modified().ok()?, metadata.len()))
            }),
    )
}

struct LaunchLogBaseline {
    game: LogFileBaseline,
    fml: LogFileBaseline,
    crash_reports: HashMap<std::path::PathBuf, CrashReportStamp>,
}

impl LaunchLogBaseline {
    fn capture(ver_dir: &std::path::Path) -> Self {
        let mut reports: Vec<_> = crash_report_files(ver_dir).into_iter().flatten().collect();
        reports.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        // 保留历史报告的文件属性，只对最近的报告读取内容，限制启动前的读取量。
        let crash_reports = reports
            .into_iter()
            .enumerate()
            .map(|(index, (path, modified, len))| {
                let content = (index < MAX_CRASH_REPORT_CONTENT_BASELINES)
                    .then(|| LogFileBaseline::capture(&path));
                (
                    path,
                    CrashReportStamp {
                        modified,
                        len,
                        content,
                    },
                )
            })
            .collect();
        Self {
            game: LogFileBaseline::capture(&ver_dir.join("logs/latest.log")),
            fml: LogFileBaseline::capture(&ver_dir.join("logs/fml-client-latest.log")),
            crash_reports,
        }
    }

    fn runtime_log(&self, log_path: Option<&Path>, ver_dir: &Path) -> [String; 3] {
        [
            log_path.map(|path| read_tail_lines(path, 200)).unwrap_or_default(),
            self.game.new_tail(&ver_dir.join("logs/latest.log"), 100),
            self.fml
                .new_tail(&ver_dir.join("logs/fml-client-latest.log"), 100),
        ]
    }
}

fn crash_log_tail(runtime_logs: &[String; 3]) -> String {
    let sections = runtime_logs
        .each_ref()
        .map(|log| log.lines().collect::<Vec<_>>());
    // 每份日志先保留自己的尾部，避免游戏日志挤掉 JVM 退出前的输出。
    let mut limits = sections.each_ref().map(|lines| lines.len().min(50));
    let mut remaining = 150 - limits.iter().sum::<usize>();
    for (lines, limit) in sections.iter().zip(&mut limits) {
        let available = remaining.min(lines.len() - *limit);
        *limit += available;
        remaining -= available;
    }
    let tails = sections
        .iter()
        .zip(limits)
        .filter(|(_, limit)| *limit > 0)
        .map(|(lines, limit)| lines[lines.len() - limit..].join("\n"))
        .collect::<Vec<_>>();
    if tails.is_empty() {
        return String::new();
    }
    // 前端按 UTF-16 计数。分别限制各来源的尾部，并给脱敏替换留出空间。
    let per_source = (57_000 - (tails.len() - 1)) / tails.len();
    tails
        .iter()
        .map(|tail| {
            let mut used = 0;
            let mut start = tail.len();
            for (offset, ch) in tail.char_indices().rev() {
                used += ch.len_utf16();
                if used > per_source {
                    break;
                }
                start = offset;
            }
            &tail[start..]
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn read_latest_new_crash_report(
    game_dir: &std::path::Path,
    baseline: &HashMap<std::path::PathBuf, CrashReportStamp>,
) -> String {
    let Some(files) = crash_report_files(game_dir) else {
        return String::new();
    };
    let mut reports = files.collect::<Vec<_>>();
    reports.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    for (path, modified, len) in reports {
        let content = match baseline.get(&path) {
            Some(old) => match &old.content {
                Some(previous) => previous.new_tail(&path, 100),
                None if old.modified == modified && old.len == len => continue,
                None => read_tail_lines(&path, 100),
            },
            None => read_tail_lines(&path, 100),
        };
        if !content.is_empty() {
            return content;
        }
    }
    String::new()
}

fn has_runtime_crash_marker(log: &str) -> bool {
    let log_lower = log.to_lowercase();
    [
        "crash report saved to",
        "this crash report has been saved to:",
        "could not save crash report to",
        "/error]: unable to launch",
        "an exception was thrown, the game will display an error screen and halt.",
        "reported exception",
        "exception in server tick loop",
        "exception ticking world",
        "exception ticking entity",
        "exception ticking block entity",
        "a fatal error has been detected by the java runtime environment",
        "exception_access_violation",
        "sigsegv",
        "---- minecraft crash report ----",
    ]
    .iter()
    .any(|marker| log_lower.contains(marker))
}

fn has_client_shutdown_log(log: &str) -> bool {
    if log.lines().any(|line| {
        line.split_once("]: ").is_some_and(|(logger, message)| {
            (logger.ends_with("[Render thread/INFO") || logger.ends_with("[Client thread/INFO"))
                && message.trim() == "Stopping!"
        })
    }) {
        return true;
    }

    // 官方启动日志配置可能使用 XML，latest.log 仍是文本格式。
    log.split("<log4j:Event ").skip(1).any(|event| {
        let Some((attributes, body)) = event.split_once('>') else {
            return false;
        };
        attributes.contains("logger=\"net.minecraft.client.Minecraft\"")
            && attributes.contains("level=\"INFO\"")
            && body
                .split_once("</log4j:Event>")
                .is_some_and(|(content, _)| {
                    content.trim() == "<log4j:Message><![CDATA[Stopping!]]></log4j:Message>"
                })
    })
}

fn has_logged_process_error(log: &str) -> bool {
    log.lines().any(|line| {
        line.contains("/ERROR]:")
            || line.contains("/FATAL]:")
            || line.trim_start().starts_with("Exception in thread ")
            || (line.trim_start().starts_with("<log4j:Event ")
                && (line.contains("level=\"ERROR\"") || line.contains("level=\"FATAL\"")))
    })
}

/// 读取日志末尾最多 1 MiB 和指定行数。
fn read_tail_lines(path: &std::path::Path, max_lines: usize) -> String {
    let Some(mut file) = open_diagnostic_log(path) else {
        return String::new();
    };
    read_file_tail_lines(&mut file, max_lines, 0)
}

pub(crate) fn process_output_code_page() -> u32 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetACP() -> u32;
        }
        unsafe { GetACP() }
    }
    #[cfg(not(windows))]
    {
        65_001
    }
}

fn read_file_tail_lines(file: &mut std::fs::File, max_lines: usize, minimum_offset: u64) -> String {
    read_file_tail_lines_with_code_page(file, max_lines, minimum_offset, process_output_code_page())
}

fn read_file_tail_lines_with_code_page(
    file: &mut std::fs::File,
    max_lines: usize,
    minimum_offset: u64,
    code_page: u32,
) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(metadata) = file.metadata() else {
        return String::new();
    };
    let file_size = metadata.len();
    let read_size = file_size
        .saturating_sub(minimum_offset)
        .min(MAX_DIAGNOSTIC_LOG_BYTES) as usize;
    if read_size == 0 || max_lines == 0 {
        return String::new();
    }
    let offset = file_size - read_size as u64;
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(read_size);
    if file.take(read_size as u64).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let lines: Vec<&[u8]> = buf.split_inclusive(|byte| *byte == b'\n').collect();
    let mut start = lines.len().saturating_sub(max_lines);
    let clipped = offset > minimum_offset;
    if clipped && start == 0 && lines.len() > 1 {
        start = 1;
    }
    let clipped_single_line = clipped && lines.len() == 1;
    lines[start..]
        .iter()
        .map(|line| {
            // 与 String::lines 一致：去掉 LF/CRLF，保留末尾单独出现的 CR。
            let bytes = line
                .strip_suffix(b"\n")
                .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
                .unwrap_or(line);
            // 窗口中只有一条超长行时保留尾部，跳过被截断的 UTF-8 字符残片。
            if clipped_single_line {
                let start = bytes
                    .iter()
                    .take(3)
                    .take_while(|&&byte| byte & 0xc0 == 0x80)
                    .count();
                if start > 0 && start < bytes.len() {
                    if let Ok(text) = std::str::from_utf8(&bytes[start..]) {
                        return text.to_string();
                    }
                }
            }
            decode_log_line(bytes, code_page)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn decode_log_line(bytes: &[u8], _code_page: u32) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    #[cfg(windows)]
    {
        // 逐行处理 UTF-8 与系统编码混合的日志。
        // 当前系统为 UTF-8 时也兼容旧 GBK 日志。
        let fallback = if _code_page == 65_001 {
            54_936
        } else {
            _code_page
        };
        if let Some(text) = decode_windows_log_bytes(bytes, fallback) {
            return text;
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(windows)]
fn decode_windows_log_bytes(bytes: &[u8], code_page: u32) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            input: *const u8,
            input_len: i32,
            output: *mut u16,
            output_len: i32,
        ) -> i32;
    }
    let input_len = i32::try_from(bytes.len()).ok()?;
    // 严格拒绝残缺的多字节序列，不能把转码失败伪装成正确的中文。
    const MB_ERR_INVALID_CHARS: u32 = 0x0008;
    let required = unsafe {
        MultiByteToWideChar(
            code_page,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            input_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if required <= 0 {
        return None;
    }
    let mut wide = vec![0u16; required as usize];
    let written = unsafe {
        MultiByteToWideChar(
            code_page,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            input_len,
            wide.as_mut_ptr(),
            required,
        )
    };
    if written != required {
        return None;
    }
    String::from_utf16(&wide).ok()
}

fn analyze_crash_log(log: &str, exit_code: i32) -> String {
    let log_lower = log.to_lowercase();

    // JVM 的通用失败行常与具体错误同时出现，先给出内存和参数的实际原因。
    if log_lower.contains("could not reserve enough space") {
        return "❌ 无法分配足够内存！\n请降低内存分配，并检查系统剩余内存和 Java 位数。"
            .to_string();
    }
    if [
        "invalid maximum heap size",
        "invalid initial heap size",
        "initial heap size set to a larger value than the maximum heap size",
    ]
    .iter()
    .any(|pattern| log_lower.contains(pattern))
    {
        return "❌ JVM 内存参数无效！\n请检查内存设置和自定义 -Xms、-Xmx 参数，初始内存不能超过最大内存。".to_string();
    }
    if log_lower.contains("unrecognized option") || log_lower.contains("unrecognized vm option") {
        return "❌ JVM 无法识别启动参数！\n请检查自定义 JVM 参数是否拼写正确、是否受当前 Java 支持；若参数来自游戏配置，请使用自动选择 Java。".to_string();
    }
    if log_lower.contains("could not create the java virtual machine") {
        return "❌ 无法创建 Java 虚拟机！\n请先查看日志中此提示之前的具体错误，并检查 JVM 参数、内存设置和 Java 路径。".to_string();
    }

    if [
        "failed to initialize opengl",
        "could not initialize opengl",
        "failed to create opengl context",
        "could not create opengl context",
        "opengl context could not be created",
        "glfw error 65542",
        "glfw error 65543",
        "wgl: the driver does not appear to support opengl",
    ]
    .iter()
    .any(|pattern| log_lower.contains(pattern))
    {
        return "⚠️ OpenGL 初始化失败！\n请检查显卡驱动是否支持游戏所需的 OpenGL 版本。".to_string();
    }

    let patterns: Vec<(&str, &str)> = vec![
        ("missing mods", "❌ 缺少前置 Mod！\n有 Mod 需要的前置依赖未安装。\n请检查游戏日志确认缺少哪些 Mod，然后安装对应的前置 Mod。"),
        ("there were errors previously", "❌ Forge Mod 加载出错！\n有 Mod 缺少依赖或版本不匹配，游戏无法启动。\n请检查 Mod 列表和前置依赖是否完整。"),
        ("errors loading minecraft", "❌ Mod 加载失败！\n有 Mod 缺少依赖或版本不匹配。\n请检查 Mod 的前置依赖是否已安装，以及 Forge 版本是否满足要求。"),
        ("missing or unsupported mandatory dependencies", "❌ 缺少必要的 Mod 依赖！\n请根据提示安装缺失的前置 Mod。"),
        ("incompatible mods found", "❌ 发现不兼容的 Mod！\nMod 之间存在版本冲突或缺少依赖。\n请根据弹窗提示安装/更新对应的 Mod。"),
        ("has been compiled by a more recent version", "❌ Java 版本过低！\n请升级 Java 或使用自动选择模式。"),
        ("unsupportedclassversionerror", "❌ Java 版本不对！\n该游戏版本需要更高版本的 Java。\n请在设置中切换为合适的 Java 版本。"),
        ("java.lang.classcastexception", "❌ 类型转换异常！\n可能是 Java 版本不匹配或 Mod 冲突。\n如果是 1.12.2 等老版本，请使用 Java 8。"),
        ("java.lang.unsupportedoperationexception", "❌ 当前操作不受支持！\n请根据异常堆栈检查对应 Mod 及运行环境。"),
        ("outofmemoryerror", "❌ 内存不足！\n请在设置中增加内存分配（建议至少 4096MB）。"),
        ("gc overhead limit exceeded", "❌ 垃圾回收占用过多！\n请增加内存或减少 Mod 数量。"),
        ("found multiple arguments for option", "❌ 启动参数重复！\n请检查自定义 JVM 参数是否与默认参数冲突。"),
        ("classnotfoundexception", "❌ 缺少必要的类文件！\n可能原因：Mod 缺少前置依赖，或游戏文件不完整。\n建议：重新安装此版本，或检查 Mod 依赖。"),
        ("nosuchfielderror", "❌ Mod 版本不兼容！\n某个 Mod 与当前游戏版本不匹配。"),
        ("nosuchmethoderror", "❌ Mod 版本冲突！\n某个 Mod 与当前游戏/Forge/Fabric 版本不兼容。\n请检查 Mod 的版本要求。"),
        ("could not find or load main class", "❌ 找不到主类！\n游戏核心文件可能损坏，请尝试重新安装此版本。"),
        ("error: missing", "❌ 缺少必要的库文件！\n请重新安装此版本以修复文件。"),
        ("mixin apply failed", "❌ Mixin 注入失败！\n某个 Mod 的 Mixin 与当前版本不兼容。\n请逐个排查最近安装的 Mod。"),
        ("fml.common.loader", "⚠️ Forge 加载出错。\n请检查 Forge 版本是否与游戏版本匹配。"),
        ("no lwjgl", "❌ 缺少 LWJGL 本地库！\n请重新安装此版本。"),
        ("unsatisfiedlinkerror", "❌ 本地库加载失败！\n可能是 natives 文件缺失或损坏。\n请删除版本的 natives 文件夹后重试。"),
        ("pixel format not accelerated", "❌ 显卡不支持 OpenGL！\n请更新显卡驱动或检查是否使用了核显。\n笔记本用户请确保游戏使用独立显卡运行。"),
        ("shader", "⚠️ 着色器加载失败！\n当前光影可能与游戏版本不兼容。\n请删除或更换光影包后重试。"),
        ("stackoverflowerror", "❌ 堆栈溢出！\n可能是 Mod 之间循环引用或递归过深。\n请排查最近安装的 Mod。"),
        ("duplicate", "⚠️ 检测到重复的 Mod！\n请检查 mods 文件夹是否有同一个 Mod 的多个版本。"),
        ("access is denied", "❌ 文件访问被拒绝！\n请以管理员身份运行，或检查游戏目录权限。"),
        ("permission denied", "❌ 权限不足！\n请检查游戏文件夹的权限设置。"),
        ("fabric.mod.json", "❌ Fabric Mod 配置无效！\n某个 Mod 的 fabric.mod.json 文件损坏或格式错误。"),
        ("requires fabric", "❌ Mod 需要 Fabric 加载器！\n请确认已安装 Fabric Loader。"),
        ("requires quilt", "❌ Mod 需要 Quilt 加载器！\n请安装 Quilt Loader 后重试。"),
        ("corrupt", "⚠️ 文件可能已损坏！\n游戏文件或存档可能损坏。\n请尝试恢复备份或重新安装。"),
        ("address already in use", "❌ 端口被占用！\n可能有其他 Minecraft 版本正在运行。\n请关闭后重试。"),
        ("exception_access_violation", "❌ Java 进程崩溃（严重错误）！\n可能是显卡驱动或 Java 版本问题。\n请更新显卡驱动和 Java 版本。"),
        ("sigsegv", "❌ Java 进程崩溃（段错误）！\n请更新 Java 版本和显卡驱动。"),
    ];

    for (pattern, msg) in &patterns {
        if log_lower.contains(pattern) {
            return msg.to_string();
        }
    }

    let last_lines: Vec<&str> = log
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(8)
        .collect();

    if last_lines.is_empty() {
        format!(
            "❌ 游戏崩溃，但日志文件为空。\n退出码: {}\n请检查 Java 路径是否正确。",
            exit_code
        )
    } else {
        let mut result = format!("❌ 游戏异常退出（退出码 {}），以下是日志最后几行：\n\n", exit_code);
        for line in last_lines.iter().rev() {
            result.push_str(line);
            result.push('\n');
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{
        append_extra_game_arguments, append_metadata_jvm_value, checked_native_total,
        ensure_native_archive_entry_limit, expand_legacy_game_arguments, is_instance_running,
        launch_file_ok, load_offline_skin_profile, md5_digest, offline_player_uuid,
        prepare_version_directory_for_launch, reserve_instance_launch, resolve_launch_identity,
        running_instance_key, running_instance_state, save_offline_skin_profile, OfflineSkinLookup,
        OfflineSkinProfile, MAX_NATIVE_ARCHIVE_ENTRIES, MAX_NATIVE_TOTAL_SIZE,
    };
    use super::{
        asset_index_path_is_redirect, ensure_native_directory, extract_native_files,
        native_manifest_is_ready, read_valid_asset_index, safe_asset_index_path,
    };
    #[cfg(windows)]
    use super::persistent_running;
    use std::time::Duration;

    #[test]
    fn 离线纹理使用旧版字符串数组且拒绝对象数组缓存() {
        for value in ["plain-texture", "中文纹理\"\\\n"] {
            let texture = serde_json::json!({"value": value, "signature": "signature"});
            let properties = super::offline_texture_user_properties(Some(&texture));
            let parsed: serde_json::Value = serde_json::from_str(&properties).unwrap();
            assert_eq!(parsed, serde_json::json!({"textures": [value]}));
            let args = expand_legacy_game_arguments(
                concat!("--userProperties $", "{user_properties}"),
                &[(concat!("$", "{user_properties}"), &properties)],
            )
            .unwrap();
            assert_eq!(args, ["--userProperties", &properties]);
            let profile = OfflineSkinProfile {
                uuid: "1234567890abcdef1234567890abcdef".to_string(),
                user_properties: properties,
                cached_at_unix: 0,
            };
            assert!(super::valid_cached_offline_skin(&profile));
        }
        for texture in [
            None,
            Some(serde_json::json!({})),
            Some(serde_json::json!({"value": ""})),
        ] {
            assert_eq!(
                super::offline_texture_user_properties(texture.as_ref()),
                "{}"
            );
        }
        for properties in [
            r#"{"textures":[{"name":"textures","value":"old-format"}]}"#,
            r#"{"textures":"wrong-type"}"#,
            r#"{"textures":[1]}"#,
            "[]",
        ] {
            assert!(!super::valid_cached_offline_skin(&OfflineSkinProfile {
                uuid: "1234567890abcdef1234567890abcdef".to_string(),
                user_properties: properties.to_string(),
                cached_at_unix: 0,
            }));
        }
    }

    #[cfg(windows)]
    #[test]
    fn 日志解码优先保留_utf8并兼容本地编码与旧中文日志() {
        // 固定字节来自 GBK 编码的“中文路径/缺少模组”，不依赖测试机器的区域设置。
        let gbk = b"\xd6\xd0\xce\xc4\xc2\xb7\xbe\xb6/\xc8\xb1\xc9\xd9\xc4\xa3\xd7\xe9";
        assert_eq!(super::decode_log_line(gbk, 936), "中文路径/缺少模组");
        assert_eq!(super::decode_log_line(gbk, 65_001), "中文路径/缺少模组");
        assert_eq!(
            super::decode_log_line("中文😀 café".as_bytes(), 936),
            "中文😀 café"
        );
        assert_eq!(super::decode_log_line(b"caf\xe9", 1252), "café");
        assert!(super::decode_windows_log_bytes(b"\x81", 936).is_none());
        assert_eq!(super::decode_log_line(b"\x81", 936), "\u{fffd}");
    }

    #[cfg(windows)]
    #[test]
    fn 日志尾行混用_gbk和_utf8时分别解码且尊重基线与行数() {
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("mixed.log");
        let old = b"OLD: reported exception\n";
        let mut bytes = old.to_vec();
        bytes.extend_from_slice(b"\xd6\xd0\xce\xc4\xb4\xed\xce\xf3\r\n");
        bytes.extend_from_slice("新的 UTF-8 日志😀\n".as_bytes());
        std::fs::write(&path, bytes).unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        let tail =
            super::read_file_tail_lines_with_code_page(&mut file, 100, old.len() as u64, 936);
        assert_eq!(tail, "中文错误\n新的 UTF-8 日志😀");
        assert_eq!(
            super::read_file_tail_lines_with_code_page(&mut file, 1, old.len() as u64, 936),
            "新的 UTF-8 日志😀"
        );
    }

    #[test]
    fn 日志行边界保留空行和单独回车且支持零行() {
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("line-boundaries.log");
        std::fs::write(&path, b"first\r\n\r\nlast\r").unwrap();
        assert_eq!(super::read_tail_lines(&path, 100), "first\n\nlast\r");
        assert_eq!(super::read_tail_lines(&path, 1), "last\r");
        assert_eq!(super::read_tail_lines(&path, 0), "");
        std::fs::write(&path, b"first\n\n").unwrap();
        assert_eq!(super::read_tail_lines(&path, 100), "first\n");
        assert_eq!(super::read_tail_lines(&path, 1), "");
    }

    #[test]
    fn 日志读取窗口截断_utf8首字符时不污染后续完整行() {
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("window.log");
        let prefix = "中丢弃\n".as_bytes();
        let tail = "\n保留中文😀\n".as_bytes();
        let mut bytes = prefix.to_vec();
        bytes.resize(
            super::MAX_DIAGNOSTIC_LOG_BYTES as usize + 1 - tail.len(),
            b'x',
        );
        bytes.extend_from_slice(tail);
        std::fs::write(&path, bytes).unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        let text = super::read_file_tail_lines_with_code_page(&mut file, usize::MAX, 0, 936);
        assert!(text.starts_with('x'));
        assert!(text.ends_with("\n保留中文😀"));
        assert!(!text.contains("丢弃"));
        assert!(!text.contains('\u{fffd}'));
    }

    #[test]
    fn 日志窗口只有一条超长行时保留末尾中文诊断() {
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("long-line.log");
        let limit = super::MAX_DIAGNOSTIC_LOG_BYTES as usize;
        let tail = "JVM 退出前的诊断内容😀";
        let mut bytes = "中".as_bytes().to_vec();
        bytes.resize(limit + 1 - tail.len(), b'x');
        bytes.extend_from_slice(tail.as_bytes());
        std::fs::write(&path, bytes).unwrap();

        let mut file = std::fs::File::open(&path).unwrap();
        let text = super::read_file_tail_lines_with_code_page(&mut file, 1, 0, 936);
        assert_eq!(text.len(), limit - 2);
        assert!(text.starts_with('x') && text.ends_with(tail));
        assert!(!text.contains('\u{fffd}'));
    }

    #[test]
    fn 本次日志忽略未变化旧内容且只读取追加部分() {
        use std::io::Write;
        let fixture = LaunchFileTestDir::new();
        let logs = fixture.0.join("logs");
        std::fs::create_dir(&logs).unwrap();
        let fml = logs.join("fml-client-latest.log");
        std::fs::write(&fml, "OLD: reported exception\n").unwrap();
        std::fs::write(logs.join("latest.log"), "OLD: exception ticking world\n").unwrap();
        let baseline = super::LaunchLogBaseline::capture(&fixture.0);
        let output = fixture.0.join("launch_output.log");
        std::fs::write(&output, "Current run stopped normally\n").unwrap();
        assert!(!super::has_runtime_crash_marker(
            &baseline.runtime_log(Some(&output), &fixture.0).join("\n")
        ));
        let mut file = std::fs::OpenOptions::new().append(true).open(&fml).unwrap();
        writeln!(file, "Current run stopped normally").unwrap();
        let normal = baseline.runtime_log(Some(&output), &fixture.0).join("\n");
        assert!(!normal.contains("OLD:"));
        assert!(!super::has_runtime_crash_marker(&normal));
        writeln!(file, "CURRENT: exception ticking entity").unwrap();
        let crash = baseline.runtime_log(Some(&output), &fixture.0).join("\n");
        assert!(!crash.contains("OLD:"));
        assert!(super::has_runtime_crash_marker(&crash));
    }

    #[test]
    fn 崩溃日志同时保留进程游戏和加载器各自的尾部() {
        let tail = super::crash_log_tail(&[
            "startup\n".repeat(200) + "JVM 致命错误",
            "game\n".repeat(100) + "游戏最后一行",
            "loader\n".repeat(100) + "加载器最后一行",
        ]);
        assert_eq!(tail.lines().count(), 150);
        assert!(tail.contains("JVM 致命错误"));
        assert!(tail.contains("游戏最后一行"));
        assert!(tail.ends_with("加载器最后一行"));
    }

    #[test]
    fn 超长崩溃日志按来源保留末尾并计入代理对长度() {
        let tail = super::crash_log_tail(&[
            "😀".repeat(20_000) + "进程末尾",
            "游戏堆栈".repeat(20_000) + "游戏末尾",
            "加载器堆栈".repeat(20_000) + "加载器末尾",
        ]);
        assert!(tail.encode_utf16().count() <= 57_000);
        assert!(tail.contains("进程末尾\n"));
        assert!(tail.contains("游戏末尾\n"));
        assert!(tail.ends_with("加载器末尾"));
    }

    #[test]
    fn 日志覆盖变长或截短以及新建文件均读取本次内容() {
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("log.txt");
        std::fs::write(&path, "OLD\n").unwrap();
        let old = super::LogFileBaseline::capture(&path);
        std::fs::write(&path, "CURRENT: reported exception\nnew detail\n").unwrap();
        assert!(old.new_tail(&path, 100).starts_with("CURRENT:"));
        let long = super::LogFileBaseline::capture(&path);
        std::fs::write(&path, "new\n").unwrap();
        assert_eq!(long.new_tail(&path, 100), "new");
        let missing = fixture.0.join("new-log.txt");
        let initial = super::LogFileBaseline::capture(&missing);
        std::fs::write(&missing, "new log\n").unwrap();
        assert_eq!(initial.new_tail(&missing, 100), "new log");
    }

    #[test]
    fn 长日志和报告覆盖改写时不能仅凭相同末尾判为未变化() {
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("rewritten.log");
        for prefix in ["".to_string(), "same prefix\n".repeat(600)] {
            let suffix = "same suffix\n".repeat(600);
            std::fs::write(&path, format!("{prefix}OLD: normal\n{suffix}")).unwrap();
            let baseline = super::LogFileBaseline::capture(&path);
            std::fs::write(&path, format!("{prefix}NEW: reported exception\n{suffix}")).unwrap();
            let current = baseline.new_tail(&path, 2000);
            assert!(current.contains("NEW: reported exception"));
            assert!(!current.contains("OLD:"));
            // 同样保留长尾部，但文件等长覆盖时也必须能识别新的头部或中间内容。
            let before = format!("{prefix}OLD: reported exception\n{suffix}");
            std::fs::write(&path, &before).unwrap();
            let baseline = super::LogFileBaseline::capture(&path);
            let after = format!("{prefix}NEW: reported exception\n{suffix}");
            assert_eq!(before.len(), after.len());
            std::fs::write(&path, after).unwrap();
            assert!(baseline
                .new_tail(&path, 2000)
                .contains("NEW: reported exception"));
        }
    }

    #[test]
    fn 日志新增内容仍限制为末尾一兆字节() {
        use std::io::Write;
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("large.log");
        std::fs::write(&path, "OLD: reported exception\n").unwrap();
        let baseline = super::LogFileBaseline::capture(&path);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all("new line\n".repeat(150_000).as_bytes())
            .unwrap();
        file.write_all(b"CURRENT TAIL\n").unwrap();
        let tail = baseline.new_tail(&path, usize::MAX);
        assert!(tail.len() <= 1024 * 1024);
        assert!(!tail.contains("OLD:"));
        assert!(tail.ends_with("CURRENT TAIL"));
    }

    #[test]
    fn 快速重启忽略旧崩溃报告并识别新增和覆盖报告() {
        let fixture = LaunchFileTestDir::new();
        let reports = fixture.0.join("crash-reports");
        std::fs::create_dir(&reports).unwrap();
        let old = reports.join("old.txt");
        std::fs::write(&old, "OLD crash\n").unwrap();
        let baseline = super::LaunchLogBaseline::capture(&fixture.0);
        assert!(
            super::read_latest_new_crash_report(&fixture.0, &baseline.crash_reports).is_empty()
        );
        std::fs::write(&old, "CURRENT crash replaces old\n").unwrap();
        assert_eq!(
            super::read_latest_new_crash_report(&fixture.0, &baseline.crash_reports),
            "CURRENT crash replaces old"
        );
        let baseline = super::LaunchLogBaseline::capture(&fixture.0);
        std::fs::write(reports.join("new.txt"), "NEW crash\n").unwrap();
        assert_eq!(
            super::read_latest_new_crash_report(&fixture.0, &baseline.crash_reports),
            "NEW crash"
        );
    }

    #[test]
    fn 历史崩溃报告限制内容读取次数且不会被当成本次崩溃() {
        let fixture = LaunchFileTestDir::new();
        let reports = fixture.0.join("crash-reports");
        std::fs::create_dir(&reports).unwrap();
        let sample = super::MAX_CRASH_REPORT_CONTENT_BASELINES;
        for index in 0..sample + 3 {
            std::fs::write(reports.join(format!("{index}.txt")), "历史报告").unwrap();
        }
        let baseline = super::LaunchLogBaseline::capture(&fixture.0);
        assert_eq!(baseline.crash_reports.len(), sample + 3);
        assert_eq!(
            baseline
                .crash_reports
                .values()
                .filter(|stamp| stamp.content.is_some())
                .count(),
            sample
        );
        assert!(
            super::read_latest_new_crash_report(&fixture.0, &baseline.crash_reports).is_empty()
        );
        std::fs::write(reports.join("current.txt"), "本次报告").unwrap();
        assert_eq!(
            super::read_latest_new_crash_report(&fixture.0, &baseline.crash_reports),
            "本次报告"
        );
    }

    #[cfg(windows)]
    #[test]
    fn 显式引用的客户端只使用实际版本的下载信息() {
        let fixture = LaunchFileTestDir::new();
        for (name, metadata) in [
            (
                "parent",
                serde_json::json!({
                    "downloads": {"client": {"url": "https://example.invalid/parent"}}
                }),
            ),
            (
                "referenced",
                serde_json::json!({
                    "downloads": {"client": {"url": "https://example.invalid/referenced"}}
                }),
            ),
            (
                "child",
                serde_json::json!({"inheritsFrom": "parent", "jar": "referenced"}),
            ),
        ] {
            let directory = super::version_dir(&fixture.0, name);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                super::version_json_path(&directory, name),
                serde_json::to_vec(&metadata).unwrap(),
            )
            .unwrap();
        }
        let merged =
            super::load_merged_version_json_for_launch(&fixture.0, "child", "x86_64").unwrap();
        assert_eq!(merged.jar_version, "referenced");
        let download = super::read_launch_client_download(&fixture.0, &merged.jar_version)
            .unwrap()
            .unwrap();
        assert_eq!(download["url"], "https://example.invalid/referenced");
        std::fs::write(
            super::version_dir(&fixture.0, "referenced").join(".oaoi_installing"),
            b"installing",
        )
        .unwrap();
        assert!(
            super::read_launch_client_download(&fixture.0, &merged.jar_version)
                .unwrap_err()
                .contains("安装尚未完成")
        );
    }

    #[test]
    fn 启动修复沿用加载器的依赖库下载地址() {
        let artifact = serde_json::json!({"url": "  "});
        for (loader, name, maven) in [
            (
                "forge",
                "net.minecraftforge:forge:1.7.10-10.13.4.1614",
                "https://maven.minecraftforge.net",
            ),
            (
                "fabric",
                "net.fabricmc:fabric-loader:1",
                "https://maven.fabricmc.net",
            ),
            (
                "quilt",
                "org.quiltmc:quilt-loader:1",
                "https://maven.quiltmc.org/repository/release",
            ),
            (
                "neoforge",
                "net.neoforged:neoforge:1",
                "https://maven.neoforged.net/releases",
            ),
        ] {
            let library = serde_json::json!({"name": name});
            let actual = super::launch_library_download_url(
                &library,
                Some(&artifact),
                "test.jar",
                loader,
                false,
            );
            assert_eq!(actual, Some(format!("{maven}/test.jar")));
        }
        let custom =
            serde_json::json!({"name": "example:test:1", "url": "https://example.invalid/repo/"});
        assert_eq!(
            super::launch_library_download_url(&custom, None, "test.jar", "fabric", false)
                .as_deref(),
            Some("https://example.invalid/repo/test.jar")
        );
    }

    #[test]
    fn 启动文件有替换备份时即使校验正确也交由下载器确认() {
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("client.jar");
        let content = b"client";
        let sha1 = sha1_smol::Sha1::from(content).digest().to_string();
        std::fs::write(&path, content).unwrap();
        let size = Some(content.len() as u64);
        assert!(!super::launch_file_needs_repair(&path, size, Some(&sha1), None));
        let backup = crate::downloader::fs::replacement_backup_path(&path);
        std::fs::write(&backup, b"old").unwrap();
        assert!(super::launch_file_needs_repair(&path, size, Some(&sha1), None));
        assert_eq!(std::fs::read(&backup).unwrap(), b"old");
    }

    #[test]
    fn 依赖元数据缺路径时补全路径并保留下载信息() {
        let library = serde_json::json!({
            "name": "example:bridge:1",
            "url": "https://libraries.minecraft.net",
            "sha1": "old-hash",
            "size": 1,
            "downloads": {"artifact": {
                "url": "https://example.invalid/source.jar",
                "sha1": "artifact-hash",
                "size": 100
            }}
        });
        let artifact = super::launch_library_artifact(&library).unwrap();
        assert_eq!(artifact.path, "example/bridge/1/bridge-1.jar");
        assert_eq!(artifact.sha1, Some("artifact-hash"));
        assert_eq!(artifact.size, Some(100));
        assert_eq!(
            super::launch_library_download_url(
                &library,
                artifact.metadata,
                &artifact.path,
                "fabric",
                false
            )
            .as_deref(),
            Some("https://example.invalid/source.jar")
        );
    }

    #[test]
    fn 离线名限制使用游戏和界面相同的字符单位() {
        assert!(super::validate_offline_player_name("abcdefghijklmnop").is_ok());
        assert!(super::validate_offline_player_name("abcdefghijklmnopq").is_err());
        assert!(super::validate_offline_player_name(&"😀".repeat(8)).is_ok());
        assert!(super::validate_offline_player_name(&"😀".repeat(9)).is_err());
        assert!(super::validate_offline_player_name("　").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn 窗口前退出返回结构化诊断并保留任务编号() {
        use std::os::windows::process::CommandExt;
        let fixture = LaunchFileTestDir::new();
        let baseline = super::LaunchLogBaseline::capture(&fixture.0);
        let path = fixture.0.join("launch_output.log");
        let credential = "fixture-game-access-token";
        std::fs::write(&path, format!("启动早期失败\n[--accessToken, {credential}]\n")).unwrap();
        let reports = fixture.0.join("crash-reports");
        std::fs::create_dir(&reports).unwrap();
        std::fs::write(reports.join("crash-client.txt"), format!("诊断附件 {credential}")).unwrap();
        let observer = super::GameExitObserver {
            version: "测试实例".to_string(),
            launch_task_id: Some("early-task".to_string()),
            access_token: Some(credential.to_string()),
            log_path: Some(path),
            ver_dir: fixture.0.clone(),
            log_baseline: baseline,
        };
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "exit /b 7"])
            .creation_flags(0x08000000)
            .spawn()
            .unwrap();
        let pid = child.id();
        let error = super::wait_for_game_window(&mut child, pid, &observer).unwrap_err();
        let payload = serde_json::to_value(error).unwrap();
        assert_eq!(payload["kind"], "game-crashed");
        assert_eq!(payload["launch_task_id"], "early-task");
        assert_eq!(payload["exit_code"], 7);
        assert!(payload["log_tail"]
            .as_str()
            .unwrap()
            .contains("启动早期失败"));
        assert!(payload["log_tail"].as_str().unwrap().contains("[已脱敏]"));
        assert!(payload["crash_report"].as_str().unwrap().contains("诊断附件 [已脱敏]"));
        assert!(!payload.to_string().contains(credential));
    }

    #[cfg(windows)]
    #[test]
    fn 到达客户端停止流程后窗口探测和运行观察都返回正常退出() {
        use std::os::windows::process::CommandExt;

        let fixture = LaunchFileTestDir::new();
        let log_baseline = super::LaunchLogBaseline::capture(&fixture.0);
        let log_path = fixture.0.join("launch_output.log");
        std::fs::write(
            &log_path,
            "[11:01:47] [Render thread/INFO]: Using graphics backend OpenGL\n\
             [11:01:51] [Render thread/INFO]: Stopping!\n",
        )
        .unwrap();
        let observer = super::GameExitObserver {
            version: "测试实例".into(),
            launch_task_id: Some("close-task".into()),
            access_token: None,
            log_path: Some(log_path),
            ver_dir: fixture.0.clone(),
            log_baseline,
        };
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "exit /b 1"])
            .creation_flags(0x08000000)
            .spawn()
            .unwrap();
        let pid = child.id();
        assert_eq!(
            super::wait_for_game_window(&mut child, pid, &observer).unwrap(),
            Some(1)
        );
        let (event, payload) = observer.wait(child).unwrap();
        assert_eq!(event, "game-exited");
        assert_eq!(payload["exit_code"], 1);
        assert_eq!(payload["launch_task_id"], "close-task");
    }

    #[cfg(windows)]
    #[test]
    fn 关闭日志不掩盖崩溃证据或原生异常() {
        use std::os::windows::process::ExitStatusExt;

        let fixture = LaunchFileTestDir::new();
        let log_baseline = super::LaunchLogBaseline::capture(&fixture.0);
        let log_path = fixture.0.join("launch_output.log");
        let observer = super::GameExitObserver {
            version: "测试实例".into(),
            launch_task_id: None,
            access_token: None,
            log_path: Some(log_path.clone()),
            ver_dir: fixture.0.clone(),
            log_baseline,
        };
        let stop = "[11:01:51] [Render thread/INFO]: Stopping!\n";
        for (log, raw_status) in [
            ("Stopping!\n".into(), 1),
            (format!("{stop}[11:01:52] [Render thread/ERROR]: 保存失败\n"), 1),
            (format!("{stop}A fatal error has been detected by the Java Runtime Environment\n"), 0),
            (stop.into(), 0xc000_0005),
        ] {
            std::fs::write(&log_path, log).unwrap();
            let crash = observer
                .classify_exit(std::process::ExitStatus::from_raw(raw_status))
                .unwrap_err();
            assert_eq!(crash.exit_code, raw_status as i32);
        }
    }

    #[test]
    fn 正版令牌过期发送可刷新错误而旧账号和离线不受误判() {
        let mut options: super::LaunchOptions = serde_json::from_value(serde_json::json!({
            "java_path": "java.exe", "game_dir": "game", "version_name": "测试实例",
            "expected_instance_identity": "fixture-id", "player_name": "Player",
            "memory_mb": 1024, "access_token": "fixture-game-token",
        })).unwrap();
        assert!(options.ensure_online_access_current().is_ok());
        options.access_token_expires_at_ms = Some(u64::MAX);
        assert!(options.ensure_online_access_current().is_ok());
        options.access_token_expires_at_ms = Some(1);
        let error = serde_json::to_value(options.ensure_online_access_current().unwrap_err()).unwrap();
        assert_eq!(error["kind"], "online-account-expired");
        options.access_token = None;
        assert!(options.ensure_online_access_current().is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn 窗口超时后正常退出和崩溃仍各产生一次原任务事件() {
        use std::os::windows::process::CommandExt;
        for crashed in [false, true] {
            let fixture = LaunchFileTestDir::new();
            let baseline = super::LaunchLogBaseline::capture(&fixture.0);
            let path = fixture.0.join("launch_output.log");
            std::fs::write(
                &path,
                if crashed {
                    "reported exception\n"
                } else {
                    "Stopping normally\n"
                },
            )
            .unwrap();
            let observer = super::GameExitObserver {
                version: "测试实例".to_string(),
                launch_task_id: Some("original-task".to_string()),
                access_token: None,
                log_path: Some(path),
                ver_dir: fixture.0.clone(),
                log_baseline: baseline,
            };
            // 管道由观察回调关闭，保证检查超时分支时子进程仍然存活，无需等待五分钟。
            let mut child = std::process::Command::new("cmd.exe")
                .args(["/D", "/C", "set /p oaoi_exit_input= & exit /b 0"])
                .creation_flags(0x08000000)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let input = child.stdin.take();
            let mut events = Vec::new();
            let result =
                super::finish_game_window_wait(child, Err("window timeout".into()), |child| {
                    drop(input);
                    events.push(observer.wait(child).unwrap());
                });
            assert!(matches!(
                result,
                Err(super::LaunchError::Message(message)) if message == "window timeout"
            ));
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].0,
                if crashed {
                    "game-crashed"
                } else {
                    "game-exited"
                }
            );
            assert_eq!(events[0].1["launch_task_id"], "original-task");
            assert_eq!(events[0].1["version"], "测试实例");
        }
    }

    #[cfg(windows)]
    #[test]
    fn 窗口结果已返回时仍观察快速退出但不重复发送已有崩溃() {
        use std::os::windows::process::CommandExt;
        let results = [
            Ok(None),
            Err("window timeout".into()),
            Ok(Some(0)),
            Err(super::LaunchError::Crash {
                kind: "game-crashed",
                report: super::LaunchCrash {
                    version: "测试实例".into(),
                    launch_task_id: None,
                    exit_code: 0,
                    diagnosis: String::new(),
                    log_tail: String::new(),
                    crash_report: String::new(),
                },
            }),
        ];
        for (index, result) in results.into_iter().enumerate() {
            let mut child = std::process::Command::new("cmd.exe")
                .args(["/D", "/C", "exit 0"])
                .creation_flags(0x08000000)
                .spawn()
                .unwrap();
            child.wait().unwrap();
            let mut calls = 0;
            let result = super::finish_game_window_wait(child, result, |mut child| {
                calls += 1;
                assert!(child.wait().unwrap().success());
            });
            assert_eq!(calls, usize::from(index < 2));
            assert_eq!(result.is_ok(), index == 0 || index == 2);
        }
    }

    #[test]
    fn 图形诊断区分正常初始化记录和图形错误() {
        let normal = "[Render thread/INFO]: Using graphics backend OpenGL, using drivers: 3.3.0\n\
                      [Render thread/INFO]: Stopping!";
        let diagnostic = super::analyze_crash_log(normal, 1);
        assert!(diagnostic.contains("退出码 1"));
        assert!(!diagnostic.contains("显卡驱动"));

        let failure = "[Render thread/ERROR]: GLFW error 65542: WGL: The driver does not appear to support OpenGL";
        assert!(super::analyze_crash_log(failure, 1).contains("OpenGL 初始化失败"));

        let xml_shutdown = "<log4j:Event logger=\"net.minecraft.client.Minecraft\" level=\"INFO\" thread=\"Render thread\">\n\
                            <log4j:Message><![CDATA[Stopping!]]></log4j:Message>\n\
                            </log4j:Event>";
        assert!(super::has_client_shutdown_log(xml_shutdown));
        assert!(!super::has_client_shutdown_log(&xml_shutdown.replace("level=\"INFO\"", "level=\"ERROR\"")));
    }

    #[test]
    fn 崩溃诊断优先内存和参数原因而非通用虚拟机失败() {
        let memory = super::analyze_crash_log(
            "Could not reserve enough space for 2097152KB object heap\nError: Could not create the Java Virtual Machine.", 1);
        assert!(memory.contains("无法分配足够内存"));
        assert!(!memory.contains("版本"));
        for detail in [
            "Invalid maximum heap size: -Xmxwrong",
            "Invalid initial heap size: -Xmswrong",
            "Initial heap size set to a larger value than the maximum heap size",
        ] {
            let message = super::analyze_crash_log(
                &format!("{detail}\nCould not create the Java Virtual Machine"),
                1,
            );
            assert!(message.contains("内存参数无效"), "{message}");
        }
        for detail in [
            "Unrecognized option: -bad-user-option",
            "Unrecognized VM option 'BadUserOption'",
            "Unrecognized option: --sun-misc-unsafe-memory-access=allow",
        ] {
            let message = super::analyze_crash_log(
                &format!("{detail}\nCould not create the Java Virtual Machine"),
                1,
            );
            assert!(message.contains("无法识别启动参数"), "{message}");
            assert!(!message.contains("版本过低"));
            assert!(!message.contains("Java 25"));
        }
    }

    #[test]
    fn 崩溃诊断不再根据通用异常推荐固定_java_版本() {
        let generic = super::analyze_crash_log("Could not create the Java Virtual Machine", 1);
        assert!(generic.contains("具体错误"));
        assert!(!generic.contains("版本与游戏不匹配"));
        assert!(!generic.contains("1.17-1.20"));
        let mixin = super::analyze_crash_log(
            "mixin apply failed\nat java.net.URLClassLoader.findClass",
            1,
        );
        assert!(mixin.contains("Mixin 注入失败"));
        let unsupported = super::analyze_crash_log("java.lang.UnsupportedOperationException", 1);
        assert!(unsupported.contains("操作不受支持"));
        assert!(!unsupported.contains("Java 版本不兼容"));
        let newer = super::analyze_crash_log(
            "UnsupportedClassVersionError: class has been compiled by a more recent version",
            1,
        );
        assert!(newer.contains("Java 版本过低"));
    }

    #[test]
    fn 元数据独立类路径在路径替换前移除() {
        for classpath in [
            "E:/Games/.minecraft/libraries/a.jar;E:/我的世界 游戏/client.jar",
            r"E:\Games\.minecraft\libraries\a.jar;E:\我的世界 游戏\client.jar",
        ] {
            let replace_vars = |source: &str| {
                assert!(!matches!(source, "-cp" | "${classpath}"));
                source.replace("${classpath}", classpath).replace('/', "\\")
            };
            let mut args = vec!["-Xmx2048m".to_string()];
            let mut derived = Vec::new();
            let mut expecting_classpath = false;
            for value in serde_json::json!(["-cp", "${classpath}", "-Dlauncher=oaoi"])
                .as_array()
                .unwrap()
            {
                append_metadata_jvm_value(
                    value, &mut args, &mut derived, &mut expecting_classpath, &replace_vars,
                );
            }
            args.extend(["-cp".to_string(), classpath.to_string(), "Main".to_string()]);
            assert_eq!(
                args,
                ["-Xmx2048m", "-Dlauncher=oaoi", "-cp", classpath, "Main"]
            );
            assert!(derived.is_empty());
        }
    }

    #[test]
    fn 元数据规则的字符串和数组类路径过滤一致() {
        let rules = serde_json::json!([
            {"rules": [{"action": "allow", "os": {"name": "windows"}}], "value": "-cp"},
            {"rules": [{"action": "allow", "os": {"name": "windows"}}], "value": "${classpath}"},
            {"rules": [{"action": "allow", "os": {"name": "windows"}}],
             "value": ["-cp", "${classpath}", "-Xss1M", false]}
        ]);
        let mut args = Vec::new();
        let mut derived = Vec::new();
        let mut expecting_classpath = false;
        for rule in rules.as_array().unwrap() {
            append_metadata_jvm_value(&rule["value"], &mut args, &mut derived, &mut expecting_classpath, &|source| {
                source.replace("${classpath}", r"E:\我的世界 游戏\client.jar")
            });
        }
        assert_eq!(args, ["-Xss1M"]);
        assert!(derived.is_empty());
    }

    #[test]
    fn 嵌入类路径保留位置且不改动已有自定义参数() {
        let mut args = vec!["-cp".to_string(), "E:/用户 自定义/custom.jar".to_string()];
        let mut derived = Vec::new();
        append_metadata_jvm_value(
            &serde_json::json!([
                "-classpath",
                "E:/外部配置/custom.jar",
                "--class-path",
                "${classpath}",
                "-DlegacyClassPath=${classpath}",
                "-Dordinary=true",
                "--class-path=extra.jar",
                "-Dmodule.path=${classpath};extra.jar"
            ]),
            &mut args,
            &mut derived,
            &mut false,
            &|source| {
                source
                    .replace("${classpath}", "E:/我的世界 游戏/a.jar")
                    .replace('/', "\\")
            },
        );
        assert_eq!(
            args,
            [
                "-cp",
                "E:/用户 自定义/custom.jar",
                r"-DlegacyClassPath=E:\我的世界 游戏\a.jar",
                "-Dordinary=true",
                r"-Dmodule.path=E:\我的世界 游戏\a.jar;extra.jar",
            ]
        );
        assert_eq!(derived, [2, 4]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_java分号实例在启动恢复前被拒绝() {
        for (game_dir, name) in [
            (r"C:\游戏\.minecraft", "含;分号版本"),
            (r"C:\含;分号游戏\.minecraft", "正常版本"),
        ] {
            let error = prepare_version_directory_for_launch(std::path::Path::new(game_dir), name)
                .unwrap_err();
            assert!(error.contains("英文分号"), "{error}");
        }
    }

    pub(super) struct LaunchFileTestDir(pub(super) std::path::PathBuf);

    impl LaunchFileTestDir {
        pub(super) fn new() -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "oaoi_launch_files_test_{}_{}_{}",
                std::process::id(),
                unique,
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join(".fixture-owner"), b"launch-files-regression").unwrap();
            Self(root)
        }
    }

    impl Drop for LaunchFileTestDir {
        fn drop(&mut self) {
            // 递归清理只允许本测试创建并持有标记的独立临时目录。
            let root = self.0.canonicalize().unwrap();
            let temp = std::env::temp_dir().canonicalize().unwrap();
            assert_eq!(root, self.0);
            assert_eq!(root.parent(), Some(temp.as_path()));
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi_launch_files_test_"));
            assert_eq!(
                std::fs::read(root.join(".fixture-owner")).unwrap(),
                b"launch-files-regression"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 启动日志正常重建且已有语言配置不被覆盖() {
        let fixture = LaunchFileTestDir::new();
        let log = fixture.0.join("launch_output.log");
        std::fs::write(&log, b"old log").unwrap();
        drop(super::create_launch_log(&log).unwrap());
        assert!(std::fs::read(&log).unwrap().is_empty());
        let options = fixture.0.join("options.txt");
        super::write_initial_options_file(&options, "zh_cn").unwrap();
        assert_eq!(std::fs::read(&options).unwrap(), b"lang:zh_cn\n");
        super::write_initial_options_file(&options, "en_us").unwrap();
        assert_eq!(std::fs::read(&options).unwrap(), b"lang:zh_cn\n");
    }

    #[test]
    fn 重建启动日志时保留原硬链接里的内容() {
        use std::io::Write;
        let fixture = LaunchFileTestDir::new();
        let original = fixture.0.join("other.log");
        let launch_log = fixture.0.join("launch_output.log");
        std::fs::write(&original, b"previous content").unwrap();
        std::fs::hard_link(&original, &launch_log).unwrap();
        let mut log = super::create_launch_log(&launch_log).unwrap();
        log.write_all(b"current launch").unwrap();
        drop(log);
        assert_eq!(std::fs::read(original).unwrap(), b"previous content");
        assert_eq!(std::fs::read(launch_log).unwrap(), b"current launch");
    }

    #[cfg(windows)]
    #[test]
    fn windows启动文件拒绝联接父级且不写入外部目录() {
        use std::os::windows::process::CommandExt;
        let fixture = LaunchFileTestDir::new();
        let outside = fixture.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let victim = outside.join("launch_output.log");
        std::fs::write(&victim, b"outside").unwrap();
        let link = fixture.0.join("instance");
        let link_text = link.to_string_lossy();
        let outside_text = outside.to_string_lossy();
        let output = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link_text.strip_prefix(r"\\?\").unwrap_or(&link_text))
            .arg(outside_text.strip_prefix(r"\\?\").unwrap_or(&outside_text))
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "创建测试目录联接失败: {:?}",
            output
        );
        assert!(super::create_launch_log(&link.join("launch_output.log"))
            .unwrap_err()
            .contains("启动日志路径不安全"));
        assert!(
            super::write_initial_options_file(&link.join("options.txt"), "zh_cn")
                .unwrap_err()
                .contains("游戏配置路径不安全")
        );
        assert!(super::read_tail_lines(&link.join("launch_output.log"), 10).is_empty());
        assert!(
            super::LogFileBaseline::capture(&link.join("launch_output.log"))
                .previous
                .is_none()
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"outside");
        assert!(!outside.join("options.txt").exists());
        std::fs::remove_dir(&link).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows启动日志和悬空语言配置拒绝文件符号链接() {
        let fixture = LaunchFileTestDir::new();
        let outside = fixture.0.join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        let log = fixture.0.join("launch_output.log");
        if let Err(error) = std::os::windows::fs::symlink_file(&outside, &log) {
            if error.raw_os_error() == Some(1314) {
                eprintln!(
                    "跳过文件符号链接回归：当前 Windows 缺少创建符号链接权限；目录联接回归仍必测"
                );
                return;
            }
            panic!("创建测试文件符号链接失败: {}", error);
        }
        assert!(super::create_launch_log(&log)
            .unwrap_err()
            .contains("启动日志路径不安全"));
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
        let missing = fixture.0.join("outside-missing.txt");
        let options = fixture.0.join("options.txt");
        std::os::windows::fs::symlink_file(&missing, &options).unwrap();
        assert!(super::write_initial_options_file(&options, "zh_cn")
            .unwrap_err()
            .contains("游戏配置路径不安全"));
        assert!(!missing.exists());
        std::fs::remove_file(log).unwrap();
        std::fs::remove_file(options).unwrap();
    }

    #[test]
    fn 启动准备恢复中断的多文件事务并保留其他实例() {
        let fixture = LaunchFileTestDir::new();
        let game_root = &fixture.0;
        let name = "启动恢复";
        let ver_dir = crate::instance::version_dir(game_root, name);
        let mods_dir = ver_dir.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let other_mod = crate::instance::version_dir(game_root, "其他实例")
            .join("mods")
            .join("alpha.jar");
        std::fs::create_dir_all(other_mod.parent().unwrap()).unwrap();
        std::fs::write(&other_mod, b"other-instance").unwrap();

        let mutation_lock =
            crate::mod_manager::mod_mutation_lock(&game_root.to_string_lossy(), name).unwrap();
        let _guard = mutation_lock.lock().unwrap();
        let transaction = crate::mod_update::begin_online_mod_transaction(game_root, name).unwrap();
        let mut backups = Vec::new();
        for (index, id) in ["alpha", "beta"].iter().enumerate() {
            let old_path = mods_dir.join(format!("{id}.jar"));
            let new_path = mods_dir.join(format!("{id}-new.jar"));
            std::fs::write(&old_path, id.as_bytes()).unwrap();
            let new_sha1 = sha1_smol::Sha1::from(b"new-mod").digest().to_string();
            let backup = crate::mod_update::prepare_online_mod_replacement(
                game_root,
                name,
                &transaction,
                &old_path,
                &new_path,
                &new_sha1,
                false,
            )
            .unwrap();
            // 模拟批次只替换了首个文件就退出，第二个文件仅有持久化预写记录。
            if index == 0 {
                std::fs::rename(&old_path, &backup).unwrap();
                std::fs::write(&new_path, b"new-mod").unwrap();
            }
            backups.push(backup);
        }

        assert_eq!(
            prepare_version_directory_for_launch(game_root, name).unwrap(),
            ver_dir
        );
        for id in ["alpha", "beta"] {
            assert_eq!(
                std::fs::read(mods_dir.join(format!("{id}.jar"))).unwrap(),
                id.as_bytes()
            );
            assert!(!mods_dir.join(format!("{id}-new.jar")).exists());
        }
        assert!(backups.iter().all(|backup| !backup.exists()));
        assert_eq!(std::fs::read(other_mod).unwrap(), b"other-instance");
        assert!(
            !crate::mod_update::recover_uncommitted_mod_update_transaction(
                game_root, name, &mods_dir
            )
            .unwrap()
        );
    }

    #[test]
    fn 启动准备遇到事务文件被外部修改时失败且保留恢复材料() {
        let fixture = LaunchFileTestDir::new();
        let game_root = &fixture.0;
        let name = "启动恢复冲突";
        let mods_dir = crate::instance::version_dir(game_root, name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let mod_path = mods_dir.join("same.jar");
        std::fs::write(&mod_path, b"old-mod").unwrap();

        let mutation_lock =
            crate::mod_manager::mod_mutation_lock(&game_root.to_string_lossy(), name).unwrap();
        let _guard = mutation_lock.lock().unwrap();
        let transaction = crate::mod_update::begin_online_mod_transaction(game_root, name).unwrap();
        let new_sha1 = sha1_smol::Sha1::from(b"new-mod").digest().to_string();
        let backup = crate::mod_update::prepare_online_mod_replacement(
            game_root,
            name,
            &transaction,
            &mod_path,
            &mod_path,
            &new_sha1,
            false,
        )
        .unwrap();
        std::fs::rename(&mod_path, &backup).unwrap();
        std::fs::write(&mod_path, b"externally-modified").unwrap();

        let error = prepare_version_directory_for_launch(game_root, name).unwrap_err();
        assert!(error.contains("自动恢复失败"), "{error}");
        assert!(error.contains("新版 Mod内容已变化"), "{error}");
        assert_eq!(std::fs::read(&mod_path).unwrap(), b"externally-modified");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old-mod");
        assert!(crate::mod_update::begin_online_mod_transaction(game_root, name).is_err());
    }

    #[test]
    fn asset_index_越界与特殊名称被拒绝且其他实例文件保留() {
        let fixture = LaunchFileTestDir::new();
        let indexes = fixture.0.join("assets").join("indexes");
        std::fs::create_dir_all(&indexes).unwrap();
        let victim = fixture
            .0
            .join("versions")
            .join("victim")
            .join("victim.json");
        std::fs::create_dir_all(victim.parent().unwrap()).unwrap();
        std::fs::write(&victim, br#"{"id":"victim"}"#).unwrap();
        for index_id in [
            "",
            ".",
            "..",
            "../../versions/victim/victim",
            r"..\..\versions\victim\victim",
            "/versions/victim/victim",
            r"C:\versions\victim\victim",
            r"C:versions\victim\victim",
            r"\\server\share\victim",
            r"\\?\C:\victim",
            "victim:stream",
            "CON",
            "NUL.json",
            "COM1",
            "LPT¹",
            "CONIN$",
            "1.21.",
            "1.21 ",
            " 1.21",
            "bad|name",
            "bad\0name",
        ] {
            assert!(
                safe_asset_index_path(&fixture.0, index_id).is_err(),
                "{index_id:?}"
            );
        }
        assert_eq!(std::fs::read(&victim).unwrap(), br#"{"id":"victim"}"#);
        assert!(std::fs::read_dir(indexes).unwrap().next().is_none());
    }

    #[test]
    fn asset_index_合法名称保持原样且支持首次创建目录() {
        let fixture = LaunchFileTestDir::new();
        let indexes = fixture.0.join("assets").join("indexes");
        let first_path = safe_asset_index_path(&fixture.0, "legacy").unwrap();
        assert_eq!(first_path, indexes.join("legacy.json"));
        assert!(!indexes.exists());
        std::fs::create_dir_all(&indexes).unwrap();
        for index_id in [
            "legacy",
            "1.7.10",
            "1.21",
            "1.21-pre1",
            "modded_index.42",
            "自定义 资源",
        ] {
            let path = safe_asset_index_path(&fixture.0, index_id).unwrap();
            assert_eq!(path, indexes.join(format!("{index_id}.json")));
            std::fs::write(&path, br#"{"objects":{}}"#).unwrap();
            assert!(read_valid_asset_index(&path, None).is_ok());
            assert_eq!(safe_asset_index_path(&fixture.0, index_id).unwrap(), path);
        }
    }

    #[test]
    fn asset_index_重解析目录和文件均不能成为修复目标() {
        for attributes in [0, 0x1, 0x10, 0x20, 0x21] {
            assert!(!asset_index_path_is_redirect(false, attributes));
        }
        for attributes in [0x400, 0x410, 0x420, 0x421] {
            assert!(asset_index_path_is_redirect(false, attributes));
        }
        assert!(asset_index_path_is_redirect(true, 0));
    }

    #[cfg(unix)]
    #[test]
    fn asset_index_拒绝目录及文件链接且保留链接目标() {
        let fixture = LaunchFileTestDir::new();
        let assets = fixture.0.join("assets");
        std::fs::create_dir(&assets).unwrap();
        let outside = fixture.0.join("versions").join("victim");
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("victim.json");
        std::fs::write(&victim, br#"{"id":"victim"}"#).unwrap();
        let indexes = assets.join("indexes");
        std::os::unix::fs::symlink(&outside, &indexes).unwrap();
        assert!(safe_asset_index_path(&fixture.0, "victim").is_err());
        std::fs::remove_file(&indexes).unwrap();
        std::fs::create_dir(&indexes).unwrap();
        std::os::unix::fs::symlink(&victim, indexes.join("victim.json")).unwrap();
        assert!(safe_asset_index_path(&fixture.0, "victim").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), br#"{"id":"victim"}"#);
    }

    #[cfg(unix)]
    #[test]
    fn asset_index_共享资源根仍可使用普通索引目录() {
        let fixture = LaunchFileTestDir::new();
        let game = fixture.0.join("game");
        let shared = fixture.0.join("shared-assets");
        std::fs::create_dir(&game).unwrap();
        std::fs::create_dir_all(shared.join("indexes")).unwrap();
        std::os::unix::fs::symlink(&shared, game.join("assets")).unwrap();
        assert_eq!(
            safe_asset_index_path(&game, "1.21").unwrap(),
            shared.join("indexes").join("1.21.json")
        );
    }

    fn write_native_test_archive(path: &std::path::Path, content: &[u8], comment: &str) {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        writer.set_comment(comment);
        writer
            .start_file(
                "platform/test.dll",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(content).unwrap();
        writer.finish().unwrap();
    }

    #[cfg(windows)]
    fn native_test_dll(machine: u16, magic: u16) -> Vec<u8> {
        let mut pe = vec![0u8; 224];
        pe[..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&64u32.to_le_bytes());
        pe[64..68].copy_from_slice(b"PE\0\0");
        pe[68..70].copy_from_slice(&machine.to_le_bytes());
        pe[84..86].copy_from_slice(&112u16.to_le_bytes());
        pe[88..90].copy_from_slice(&magic.to_le_bytes());
        pe
    }

    #[cfg(windows)]
    #[test]
    fn arm64_原生库在解压前按实际_pe_架构校验() {
        let fixture = LaunchFileTestDir::new();
        let jar = fixture.0.join("native.jar");
        for (machine, expected) in [(0x8664u16, false), (0xaa64, true)] {
            let pe = native_test_dll(machine, 0x020b);
            write_native_test_archive(&jar, &pe, "");
            let mut archive = zip::ZipArchive::new(std::fs::File::open(&jar).unwrap()).unwrap();
            assert_eq!(
                super::select_native_archive_entries(&mut archive, &fixture.0, Some("arm64"), None)
                    .is_ok(),
                expected
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn 混合原生库依_java_架构展开同名_dll() {
        use std::io::Write;
        let fixture = LaunchFileTestDir::new();
        let jar = fixture.0.join("mixed-native.jar");
        let x64 = native_test_dll(0x8664, 0x020b);
        let arm = native_test_dll(0xaa64, 0x020b);
        let x86 = native_test_dll(0x014c, 0x010b);
        let write_archive = |entries: &[(&str, &[u8])]| {
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
            for (name, data) in entries {
                writer
                    .start_file(
                        *name,
                        zip::write::SimpleFileOptions::default()
                            .compression_method(zip::CompressionMethod::Stored),
                    )
                    .unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        };
        write_archive(&[
            ("mingled/first/test.dll", &x64),
            ("mingled/second/test.dll", &x86),
            ("mingled/third/test.dll", &arm),
        ]);
        for (arch, expected) in [("x86_64", &x64), ("arm64", &arm), ("x86", &x86)] {
            let mut archive = zip::ZipArchive::new(std::fs::File::open(&jar).unwrap()).unwrap();
            let dir = fixture.0.join(arch);
            std::fs::create_dir(&dir).unwrap();
            let files = extract_native_files(&mut archive, &dir, Some(arch), None).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(std::fs::read(dir.join("test.dll")).unwrap(), *expected);
        }
        write_archive(&[("first/unique.dll", &x64), ("second/unique.dll", &x64)]);
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&jar).unwrap()).unwrap();
        assert!(
            extract_native_files(&mut archive, &fixture.0, Some("x86_64"), None)
                .unwrap_err()
                .contains("同名输出")
        );
        assert!(!fixture.0.join("unique.dll").exists());
    }

    #[cfg(windows)]
    #[test]
    fn native_归档变化后重新展开等长旧库并更新完成清单() {
        let fixture = LaunchFileTestDir::new();
        let natives = fixture.0.join("natives");
        let jar = fixture.0.join("native.jar");
        let marker = natives.join(super::NATIVE_MANIFEST_NAME);
        let native = |suffix| {
            let mut pe = native_test_dll(0x8664, 0x020b);
            pe.push(suffix);
            pe
        };
        let old = native(1);
        let new = native(2);
        let files = [super::NativeArchive { path: jar.clone(), size: None, sha1: None }];
        write_native_test_archive(&jar, &old, "");
        ensure_native_directory(&natives, "x86_64", &files, None).unwrap();
        let hashes = [crate::downloader::fs::hash_file_sha1(&jar).unwrap()];
        assert!(native_manifest_is_ready(&natives, "x86_64", &hashes, None));
        assert!(!native_manifest_is_ready(&natives, "arm64", &hashes, None));
        std::fs::write(&marker, b"{\"revision\":2}").unwrap();
        assert!(!native_manifest_is_ready(&natives, "x86_64", &hashes, None));
        ensure_native_directory(&natives, "x86_64", &files, None).unwrap();
        std::fs::write(natives.join("test.dll"), &new).unwrap();
        assert!(!native_manifest_is_ready(&natives, "x86_64", &hashes, None));
        ensure_native_directory(&natives, "x86_64", &files, None).unwrap();
        assert_eq!(std::fs::read(natives.join("test.dll")).unwrap(), old);

        write_native_test_archive(&jar, &new, "");
        ensure_native_directory(&natives, "x86_64", &files, None).unwrap();
        assert_eq!(std::fs::read(natives.join("test.dll")).unwrap(), new);
    }

    #[cfg(windows)]
    #[test]
    fn 归档缺失时仅复用与可信摘要和架构一致的原生库缓存() {
        let fixture = LaunchFileTestDir::new();
        let natives = fixture.0.join("natives");
        let path = fixture.0.join("native.jar");
        let dll = native_test_dll(0x8664, 0x020b);
        write_native_test_archive(&path, &dll, "");
        let sha1 = crate::downloader::fs::hash_file_sha1(&path).unwrap();
        let archive = super::NativeArchive { path: path.clone(), size: None, sha1: Some(&sha1) };
        ensure_native_directory(&natives, "x86_64", &[archive], None).unwrap();
        std::fs::remove_file(path).unwrap();

        let reuse = |arch, digest| {
            super::native_cache_matches_archive_declarations(&natives, arch, [digest], None).unwrap()
        };
        assert!(reuse("x86_64", Some(sha1.as_str())));
        assert!(!reuse("arm64", Some(sha1.as_str())));
        assert!(!reuse("x86_64", None));
        assert!(!reuse("x86_64", Some("0000000000000000000000000000000000000000")));
        std::fs::write(natives.join("test.dll"), b"modified").unwrap();
        assert!(!reuse("x86_64", Some(sha1.as_str())));
    }

    #[cfg(windows)]
    #[test]
    fn 原生库归档会保留已知摘要并在发布锁内复核() {
        let fixture = LaunchFileTestDir::new();
        let natives = fixture.0.join("natives");
        let path = fixture.0.join("native.jar");
        let dll = native_test_dll(0x8664, 0x020b);
        write_native_test_archive(&path, &dll, "");
        let size = std::fs::metadata(&path).unwrap().len();
        let sha1 = crate::downloader::fs::hash_file_sha1(&path).unwrap();
        let mut archive = super::NativeArchive { path, size: Some(size), sha1: Some(&sha1) };
        archive.merge_requirements(None, None).unwrap();
        assert!(archive.merge_requirements(None, Some("0000000000000000000000000000000000000000")).is_err());
        let mut different = dll;
        different[0x7f] = 1;
        write_native_test_archive(&archive.path, &different, "");
        assert_eq!(std::fs::metadata(&archive.path).unwrap().len(), size);
        assert!(ensure_native_directory(&natives, "x86_64", &[archive], None).unwrap_err().contains("摘要不匹配"));
        assert!(!natives.exists());
    }

    #[cfg(windows)]
    #[test]
    fn 原生库从摘要到解压共用拒绝改写和替换的句柄() {
        let fixture = LaunchFileTestDir::new();
        let path = fixture.0.join("native.jar");
        let dll = native_test_dll(0x8664, 0x020b);
        write_native_test_archive(&path, &dll, "");
        let mut file = crate::downloader::fs::open_stable_read(&path).unwrap();
        let digest = crate::downloader::fs::hash_reader_sha1(&mut file, None).unwrap();
        assert!(std::fs::rename(&path, path.with_extension("moved")).is_err());
        assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
        std::io::Seek::rewind(&mut file).unwrap();
        let stage = fixture.0.join("stage");
        super::write_native_stage(&stage, "x86_64", &[digest], [(path.as_path(), file)], None).unwrap();
        assert_eq!(std::fs::read(stage.join("test.dll")).unwrap(), dll);
    }

    #[cfg(windows)]
    #[test]
    fn 原生库发布中断后接管已通过校验的暂存目录() {
        let fixture = LaunchFileTestDir::new();
        let natives = fixture.0.join("natives");
        let path = fixture.0.join("native.jar");
        write_native_test_archive(&path, &native_test_dll(0x8664, 0x020b), "");
        let hashes = [crate::downloader::fs::hash_file_sha1(&path).unwrap()];
        let pending = super::NativePublication::begin(super::NativePublication::journal(&natives).unwrap()).unwrap();
        super::write_native_stage(&pending.stage, "x86_64", &hashes, [(path.as_path(), crate::downloader::fs::open_stable_read(&path).unwrap())], None).unwrap();
        std::fs::create_dir(&pending.backup).unwrap();
        let pending = super::NativePublication::load(pending.journal).unwrap().unwrap();
        assert!(pending.finish(&natives, "x86_64", &hashes, None).unwrap());
        assert!(native_manifest_is_ready(&natives, "x86_64", &hashes, None));
        assert!(!pending.stage.exists() && !pending.backup.exists() && !pending.journal.exists());
    }

    #[cfg(windows)]
    #[test]
    fn 不同归档的同名原生库冲突时保留已完成目录() {
        let fixture = LaunchFileTestDir::new();
        let natives = fixture.0.join("natives");
        let first = super::NativeArchive { path: fixture.0.join("first.jar"), size: None, sha1: None };
        let second = super::NativeArchive { path: fixture.0.join("second.jar"), size: None, sha1: None };
        let a = native_test_dll(0x8664, 0x020b);
        let mut b = a.clone();
        b.push(1);
        write_native_test_archive(&first.path, &a, "");
        let archives = [first, second];
        ensure_native_directory(&natives, "x86_64", &archives[..1], None).unwrap();

        write_native_test_archive(&archives[1].path, &a, "相同 DLL，不同归档");
        ensure_native_directory(&natives, "x86_64", &archives, None).unwrap();
        write_native_test_archive(&archives[1].path, &b, "同名 DLL 内容不同");
        let error = ensure_native_directory(&natives, "x86_64", &archives, None).unwrap_err();
        assert!(error.contains("同名文件"), "{error}");
        assert_eq!(std::fs::read(natives.join("test.dll")).unwrap(), a);

        ensure_native_directory(&natives, "x86_64", &[], None).unwrap();
        assert!(!natives.join("test.dll").exists());
        assert_eq!(std::fs::read_dir(&natives).unwrap().count(), 1);
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{:02x}", byte)).collect()
    }

    #[test]
    fn 自定义_jvm_参数保留_windows_路径中的单引号() {
        let arguments = super::split_command_args(
            r#"-javaagent:E:\D'Arcy\agent.jar -Dpath="E:\D'Arcy Tools" -Dlabel='旧 参数' -javaagent:'E:\Agent Tools\agent.jar'"#,
            false,
        )
        .unwrap();
        assert_eq!(
            arguments,
            [
                r"-javaagent:E:\D'Arcy\agent.jar",
                r"-Dpath=E:\D'Arcy Tools",
                "-Dlabel=旧 参数",
                r"-javaagent:E:\Agent Tools\agent.jar",
            ]
        );
        assert!(super::split_command_args("-Dlabel='未闭合", false).is_err());
    }

    #[test]
    fn 旧版参数保留空格路径与皮肤_json() {
        let path = r"E:\My Games\.minecraft\versions\My Pack";
        let properties = r#"{"textures":["abc"]}"#;
        let arguments = expand_legacy_game_arguments(
            "--gameDir ${game_directory} --userProperties ${user_properties} --label \"固定 名称\"",
            &[
                ("${game_directory}", path),
                ("${user_properties}", properties),
            ],
        )
        .unwrap();
        assert_eq!(
            arguments,
            vec![
                "--gameDir",
                path,
                "--userProperties",
                properties,
                "--label",
                "固定 名称"
            ]
        );
        assert!(expand_legacy_game_arguments("--label \"未闭合", &[]).is_err());
    }

    #[test]
    fn 旧版正版会话带身份且裸令牌占位符保持原值() {
        let token = "test_access_token";
        let uuid = "01234567-89ab-cdef-0123-456789abcdef";
        let session = super::legacy_auth_session(Some(token), uuid);
        let args = expand_legacy_game_arguments(
            "--username ${auth_player_name} --session ${auth_session} --accessToken ${auth_access_token}",
            &[
                ("${auth_player_name}", "TestPlayer"),
                ("${auth_session}", &session),
                ("${auth_access_token}", token),
            ],
        )
        .unwrap();
        assert_eq!(
            args,
            [
                "--username",
                "TestPlayer",
                "--session",
                "token:test_access_token:0123456789abcdef0123456789abcdef",
                "--accessToken",
                token,
            ]
        );
        assert!(!super::redact_launch_argument(&args, 3, Some(token)).contains(token));
        assert!(!super::redact_launch_argument(&args, 5, Some(token)).contains(token));
        for offline_token in [None, Some(""), Some("0")] {
            let session = super::legacy_auth_session(offline_token, uuid);
            let args = expand_legacy_game_arguments(
                "${auth_player_name} ${auth_session}",
                &[
                    ("${auth_player_name}", "TestPlayer"),
                    ("${auth_session}", &session),
                ],
            )
            .unwrap();
            assert_eq!(args, ["TestPlayer", "0"]);
        }
    }

    #[test]
    fn md5_matches_standard_vectors() {
        assert_eq!(hex(&md5_digest(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(&md5_digest(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn offline_uuid_matches_minecraft_algorithm() {
        assert_eq!(
            offline_player_uuid("Notch"),
            "b50ad385829d3141a2167e7d7539ba7f"
        );
    }

    #[test]
    fn 皮肤查询未完成和已缓存时使用相同离线身份() {
        let (_sender, receiver) = std::sync::mpsc::sync_channel(1);
        let (first_uuid, first_profile) = resolve_launch_identity(
            "Notch",
            None,
            Some(OfflineSkinLookup {
                cached: None,
                receiver: Some(receiver),
            }),
        );
        let profile = OfflineSkinProfile {
            uuid: "0123456789abcdef0123456789abcdef".to_string(),
            user_properties: r#"{"textures":["cached-texture"]}"#.to_string(),
            cached_at_unix: 1,
        };
        let (next_uuid, next_profile) = resolve_launch_identity(
            "Notch",
            None,
            Some(OfflineSkinLookup {
                cached: Some(profile.clone()),
                receiver: None,
            }),
        );
        assert!(first_profile.is_none());
        assert_eq!(first_uuid, "b50ad385829d3141a2167e7d7539ba7f");
        assert_eq!(first_uuid, next_uuid);
        assert_eq!(
            next_profile.unwrap().user_properties,
            profile.user_properties
        );
        let (online_uuid, _) = resolve_launch_identity("Notch", Some(&profile.uuid), None);
        assert_eq!(online_uuid, profile.uuid);
    }

    #[test]
    fn 离线皮肤只使用进程内缓存且接收结果不等待() {
        let player_name = format!("Skin{}", std::process::id());
        let profile = OfflineSkinProfile {
            uuid: "0123456789abcdef0123456789abcdef".to_string(),
            user_properties: "{}".to_string(),
            cached_at_unix: 1,
        };
        save_offline_skin_profile(&player_name, &profile).unwrap();
        assert_eq!(
            load_offline_skin_profile(&player_name).unwrap().uuid,
            profile.uuid
        );

        let (_sender, receiver) = std::sync::mpsc::sync_channel(1);
        let lookup = OfflineSkinLookup {
            cached: Some(profile.clone()),
            receiver: Some(receiver),
        };
        assert_eq!(lookup.resolve_without_waiting().unwrap().uuid, profile.uuid);
    }

    #[test]
    fn 同一实例只能保留一个启动占位且不同实例可以并行() {
        let fixture = LaunchFileTestDir::new();
        let game_dir = fixture.0.to_string_lossy();
        let mut registration = reserve_instance_launch(&game_dir, "TestVersion").unwrap();

        assert!(is_instance_running(&game_dir, "TestVersion").unwrap());
        assert!(reserve_instance_launch(&game_dir, "TestVersion").is_err());
        #[cfg(windows)]
        assert!(reserve_instance_launch(&game_dir, "testversion").is_err());
        let other_registration = reserve_instance_launch(&game_dir, "OtherVersion").unwrap();
        #[cfg(windows)]
        let mut process = persistent_running::test_support::TestProcess::new();
        #[cfg(windows)]
        {
            registration.prepare_spawn().unwrap();
            registration.attach_process(&process.0).unwrap();
        }
        assert!(is_instance_running(&game_dir, "TestVersion").unwrap());

        drop(other_registration);
        #[cfg(windows)]
        process.stop();
        drop(registration);
        assert!(!is_instance_running(&game_dir, "TestVersion").unwrap());
        assert!(!is_instance_running(&game_dir, "OtherVersion").unwrap());
    }

    #[test]
    fn 等待一个实例的运行记录时其他实例仍可登记() {
        let fixture = LaunchFileTestDir::new();
        let game_dir = fixture.0.to_string_lossy();
        let slow_state = running_instance_state(&running_instance_key(&game_dir, "slow")).unwrap();
        let slow_guard = slow_state.lock().unwrap();
        std::thread::scope(|scope| {
            let (ready, registered) = std::sync::mpsc::sync_channel(0);
            let directory = game_dir.as_ref();
            scope.spawn(move || {
                let fast = reserve_instance_launch(directory, "fast").unwrap();
                ready.send(()).ok();
                drop(fast);
            });
            let result = registered.recv_timeout(Duration::from_secs(5));
            drop(slow_guard);
            assert!(result.is_ok());
        });
    }

    #[cfg(windows)]
    #[test]
    fn windows_独立_unicode_实例运行登记互不影响() {
        let fixture = LaunchFileTestDir::new();
        let game_dir = fixture.0.to_string_lossy();
        let versions = fixture.0.join(".minecraft").join("versions");
        for name in ["K", "K", "Σ"] {
            std::fs::create_dir_all(versions.join(name)).unwrap();
        }
        assert_ne!(
            versions.join("K").canonicalize().unwrap(),
            versions.join("K").canonicalize().unwrap()
        );
        let mut first = reserve_instance_launch(&game_dir, "K").unwrap();
        assert!(is_instance_running(&game_dir, "k").unwrap());
        assert!(!is_instance_running(&game_dir, "K").unwrap());
        assert!(reserve_instance_launch(&game_dir, "k").is_err());
        let second = reserve_instance_launch(&game_dir, "K").unwrap();
        let mut process = persistent_running::test_support::TestProcess::new();
        first.prepare_spawn().unwrap();
        first.attach_process(&process.0).unwrap();
        let greek = reserve_instance_launch(&game_dir, "Σ").unwrap();
        assert!(reserve_instance_launch(&game_dir, "σ").is_err());
        assert!(is_instance_running(&game_dir, "σ").unwrap());

        let other_game = fixture.0.join("other");
        let other = reserve_instance_launch(&other_game.to_string_lossy(), "K").unwrap();
        process.stop();
        drop(first);
        assert!(!is_instance_running(&game_dir, "K").unwrap());
        assert!(is_instance_running(&game_dir, "K").unwrap());
        assert!(is_instance_running(&other_game.to_string_lossy(), "K").unwrap());
        drop(second);
        drop(greek);
        drop(other);
        assert!(!is_instance_running(&game_dir, "K").unwrap());
        assert!(!is_instance_running(&game_dir, "σ").unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn windows_内存登记丢失后仍阻止活跃实例删除和重复启动() {
        let fixture = LaunchFileTestDir::new();
        let game_dir = fixture.0.to_string_lossy();
        let mut registration = reserve_instance_launch(&game_dir, "重开测试").unwrap();
        registration.prepare_spawn().unwrap();
        let mut process = persistent_running::test_support::TestProcess::new();
        registration.attach_process(&process.0).unwrap();
        drop(registration);
        let state = running_instance_state(&running_instance_key(&game_dir, "重开测试")).unwrap();
        assert!(!*state.lock().unwrap());
        assert!(is_instance_running(&game_dir, "重开测试").unwrap());
        assert!(reserve_instance_launch(&game_dir, "重开测试").is_err());
        process.stop();
        assert!(!is_instance_running(&game_dir, "重开测试").unwrap());
        let _next = reserve_instance_launch(&game_dir, "重开测试").unwrap();
    }

    #[test]
    fn 未声明大小时零字节启动文件无效() {
        let path =
            std::env::temp_dir().join(format!("oaoi-empty-launch-file-{}", std::process::id()));
        std::fs::write(&path, []).unwrap();
        assert!(!launch_file_ok(&path, None, None, None));
        assert!(!launch_file_ok(&path, Some(0), None, None));
        std::fs::write(&path, [1]).unwrap();
        assert!(launch_file_ok(&path, None, None, None));
        assert!(!launch_file_ok(&path, Some(0), None, None));
        assert!(launch_file_ok(&path, Some(1), None, None));
        assert!(!launch_file_ok(&path, Some(2), None, None));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn 无摘要无大小的旧库在损坏时修复并允许完好文件离线使用() {
        use std::io::Write;

        let path = std::env::temp_dir().join(format!(
            "oaoi-legacy-fabric-{:x}.jar",
            rand::random::<u64>()
        ));
        let mut jar = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        jar.start_file(
            "mappings.tiny",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )
        .unwrap();
        jar.write_all(b"mapping data").unwrap();
        let valid = jar.finish().unwrap().into_inner();
        let size = valid.len() as u64;
        std::fs::write(&path, &valid).unwrap();
        assert!(!super::launch_jar_needs_repair(&path, Some(size), None, None));

        let mut changed = valid;
        let start = changed
            .windows(b"mapping data".len())
            .position(|bytes| bytes == b"mapping data")
            .unwrap();
        changed[start] = b'M';
        std::fs::write(&path, changed).unwrap();
        assert!(super::launch_jar_needs_repair(&path, Some(size), None, None));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn native_归档数量与展开总量都有边界限制() {
        assert!(ensure_native_archive_entry_limit(MAX_NATIVE_ARCHIVE_ENTRIES).is_ok());
        assert!(ensure_native_archive_entry_limit(MAX_NATIVE_ARCHIVE_ENTRIES + 1).is_err());
        assert_eq!(
            checked_native_total(0, MAX_NATIVE_TOTAL_SIZE, false).unwrap(),
            MAX_NATIVE_TOTAL_SIZE
        );
        assert!(checked_native_total(MAX_NATIVE_TOTAL_SIZE, 1, false).is_err());
        assert!(checked_native_total(MAX_NATIVE_TOTAL_SIZE, 1, true).is_err());
    }

    #[test]
    fn 原生库清单拒绝超限的有效_json() {
        let fixture = LaunchFileTestDir::new();
        let natives = fixture.0.join("natives");
        std::fs::create_dir(&natives).unwrap();
        let marker = natives.join(super::NATIVE_MANIFEST_NAME);
        let source = super::NativeExtractionManifest {
            revision: super::NATIVE_EXTRACTION_REVISION,
            java_arch: "x86_64".to_string(),
            archives: Vec::new(),
            files: Vec::new(),
        };
        let mut bytes = serde_json::to_vec(&source).unwrap();
        std::fs::write(&marker, &bytes).unwrap();
        assert!(super::native_manifest_is_ready(&natives, "x86_64", &[], None));
        // 仅追加合法空白，确保拒绝来自体积限制而不是解析错误。
        bytes.resize(super::NATIVE_MANIFEST_MAX_BYTES as usize + 1, b' ');
        std::fs::write(&marker, bytes).unwrap();
        assert!(!super::native_manifest_is_ready(&natives, "x86_64", &[], None));
    }

    #[test]
    fn 普通启动延后资源对象检查且手动修复仍同步检查() {
        let fixture = LaunchFileTestDir::new();
        let assets = fixture.0.join("assets");
        let index_path = assets.join("indexes/fixture.json");
        let content = b"resource fixture";
        let hash = sha1_smol::Sha1::from(content).digest().to_string();
        let object = assets.join("objects").join(&hash[..2]).join(&hash);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(&object, content).unwrap();
        let index = serde_json::json!({
            "objects": {
                "sound/test.ogg": { "hash": hash, "size": content.len() }
            }
        });

        let background = super::prepare_modern_launch_assets(
            &index_path,
            index.clone(),
            false,
            None,
            |_, _, _| panic!("普通启动在窗口出现之前不应检查资源对象"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(background.index_path, index_path);
        assert_eq!(background.index, index);

        let checked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = checked.clone();
        let deferred = super::prepare_modern_launch_assets(
            &index_path,
            index,
            true,
            None,
            move |stage, _, _| {
                if stage == "assets-preflight" {
                    observed.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            },
        )
        .unwrap();
        assert!(deferred.is_none());
        assert!(checked.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn 启动文件修复的取消贯穿原生库阶段() {
        let fixture = LaunchFileTestDir::new();
        let task = format!("{:032x}", rand::random::<u128>());
        let registration = super::LaunchRepairRegistration::start(Some(&task)).unwrap().unwrap();
        super::cancel_launch_repair(task.clone()).unwrap();
        let cancel = Some(registration.flag.as_ref());
        let natives = fixture.0.join("natives");
        let result = super::ensure_native_directory(&natives, "x86_64", &[], cancel);
        assert!(matches!(super::launch_repair_result(result, cancel), Err(super::LaunchError::RepairCancelled { .. })));
        assert!(!natives.exists());
        assert!(crate::instance::begin_install_commit(&registration.key).is_err());
        drop(registration);
        assert!(super::cancel_launch_repair(task).is_err());
    }

    #[test]
    fn 缺失占位值时同时移除参数名() {
        let game_args = serde_json::json!([
            "--username",
            "${auth_player_name}",
            "--clientId",
            "${clientid}",
            "--xuid",
            "${auth_xuid}",
            "--userProperties",
            "${user_properties}",
            "--demo"
        ]);
        let mut args = Vec::new();
        append_extra_game_arguments(&mut args, game_args.as_array().unwrap(), "x86_64", "{}");

        assert_eq!(args, ["--userProperties", "{}", "--demo"]);
    }

    #[cfg(windows)]
    #[test]
    fn 游戏参数展开_windows_规则且试用和快速加入保持关闭() {
        let game_args = serde_json::json!([
            {"rules":[{"action":"allow","os":{"name":"windows","arch":"amd64"}}],
                "value":["--username","${auth_player_name}","--loaderFlag","enabled"]},
            {"rules":[{"action":"allow","os":{"name":"windows"}}], "value":"--enabled"},
            {"rules":[{"action":"allow","os":{"name":"windows","arch":"arm64"}}],
                "value":"--arm-only"},
            {"rules":[{"action":"allow","os":{"name":"linux"}}], "value":"--linux-only"},
            {"rules":[{"action":"allow","features":{"is_demo_user":true}}], "value":"--demo"},
            {"rules":[{"action":"allow","features":{"has_quick_plays_support":true}}],
                "value":["--quickPlayPath","${quickPlayPath}"]},
            {"rules":[{"action":"allow","os":{"name":"windows"}},
                {"action":"disallow","features":{"is_demo_user":true}}], "value":"--normal"}
        ]);
        let mut args = Vec::new();
        append_extra_game_arguments(&mut args, game_args.as_array().unwrap(), "x86_64", "{}");

        assert_eq!(args, ["--loaderFlag", "enabled", "--enabled", "--normal"]);
    }
}
