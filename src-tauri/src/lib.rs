macro_rules! eprintln {
    ($($arg:tt)*) => {{
        let mut stderr = std::io::stderr();
        let _ = std::io::Write::write_fmt(&mut stderr, format_args!($($arg)*));
        let _ = std::io::Write::write_all(&mut stderr, b"\n");
    }};
}

mod auth;
mod auth_storage;
mod downloader;
mod fabric_upgrade;
mod installer;
mod instance;
mod java_detect;
mod java_download;
mod launch;
mod mod_analyzer;
mod mod_download;
mod mod_manager;
mod mod_search;
mod mod_update;
mod modcn;
mod modpack;
mod modpack_export;
mod modpack_search;
mod modpack_sources;
mod offline_policy;
mod p2p;
mod transaction_lock;
#[cfg(windows)]
pub mod update_restart;
pub mod update_state;
mod versions;
#[cfg(windows)]
mod windows_paths;

pub mod secrets {
    include!(concat!(env!("OUT_DIR"), "/secrets.rs"));
}

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::window::Color;
use tauri::Emitter;
use tauri::Manager;
use tokio_util::sync::CancellationToken;

const UPDATE_MANIFEST_URLS: [&str; 2] = [
    "https://gitee.com/iszaizai/oaoi/raw/main/update/latest.json",
    "https://gitee.com/iszaizai/oaoi/raw/master/update/latest.json",
];

const CHANGELOG_URLS: [&str; 2] = [
    "https://gitee.com/iszaizai/oaoi/raw/main/update/changelog.json",
    "https://gitee.com/iszaizai/oaoi/raw/master/update/changelog.json",
];

const AI_RESPONSE_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
struct AiRequestState {
    requests: Mutex<AiRequests>,
}

#[derive(Default)]
struct AiRequests {
    active: HashMap<String, CancellationToken>,
    cancelled_before_start: VecDeque<(String, std::time::Instant)>,
}

impl AiRequests {
    fn prune_cancelled(&mut self) {
        let lifetime = std::time::Duration::from_secs(30);
        self.cancelled_before_start
            .retain(|(_, cancelled)| cancelled.elapsed() < lifetime);
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct UpdateManifest {
    version: String,
    url: String,
    sha256: Option<String>,
    notes: Option<String>,
    mirror_url: Option<String>,
    #[serde(skip_deserializing)]
    newer_than_current: bool,
}

static UPDATE_INSTALLING: AtomicBool = AtomicBool::new(false);

struct UpdateInstallGuard;

impl UpdateInstallGuard {
    fn acquire() -> Result<Self, String> {
        UPDATE_INSTALLING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "已有更新任务正在执行".to_string())?;
        Ok(Self)
    }
}

impl Drop for UpdateInstallGuard {
    fn drop(&mut self) {
        UPDATE_INSTALLING.store(false, Ordering::Release);
    }
}

#[tauri::command]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
async fn get_update_manifest() -> Result<UpdateManifest, String> {
    tokio::task::spawn_blocking(fetch_update_manifest)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_changelog() -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(fetch_changelog)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn install_update(
    app_handle: tauri::AppHandle,
    startup: tauri::State<'_, UpdateStartupConfirmation>,
    version: String,
    url: String,
    mirror_url: Option<String>,
    sha256: String,
) -> Result<(), String> {
    if startup.update_pending() {
        return Err("启动器正在确认上次更新，请稍后重试。".to_string());
    }
    let install_guard = UpdateInstallGuard::acquire()?;
    let confirm_previous = startup.confirm;
    tokio::task::spawn_blocking(move || {
        if let Some(confirm) = confirm_previous {
            match confirm() {
                Ok(None) => {}
                Ok(Some(error)) | Err(error) => {
                    return Err(format!("上次更新仍有待清理文件，请处理后重试：{error}"));
                }
            }
        }
        let handoff =
            do_install_update(&app_handle, &version, &url, mirror_url.as_deref(), &sha256)?;
        // 助手启动后保持交接状态，直到当前进程真正退出。
        std::mem::forget(install_guard);
        std::mem::forget(handoff);
        app_handle.exit(0);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn normalize_update_sha256(value: &str) -> Result<String, String> {
    let hash = value.trim().to_ascii_lowercase();
    if hash.is_empty() {
        return Err("更新清单缺少 sha256，已拒绝安装".to_string());
    }
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("更新清单 sha256 格式错误，已拒绝安装".to_string());
    }
    Ok(hash)
}

pub fn parse_update_version(value: &str) -> Result<semver::Version, String> {
    let value = value.trim();
    let value = value.strip_prefix(['v', 'V']).unwrap_or(value);
    semver::Version::parse(value).map_err(|_| "更新版本号无效".to_string())
}

fn update_mirror(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|url| !url.is_empty())
}

fn do_install_update(
    app_handle: &tauri::AppHandle,
    version: &str,
    url: &str,
    mirror_url: Option<&str>,
    sha256: &str,
) -> Result<instance::UpdateHandoffGuard<'static>, String> {
    #[cfg(windows)]
    update_restart::ensure_unprivileged_update()?;

    // 后端重新读取发布清单，核对界面确认的版本、地址和摘要。
    let expected_version = parse_update_version(version)?;
    let manifest = fetch_update_manifest()?;
    let expected_hash = normalize_update_sha256(manifest.sha256.as_deref().unwrap_or_default())?;
    if !manifest.newer_than_current {
        return Err("发布版本不高于当前版本，已停止更新".to_string());
    }
    if parse_update_version(&manifest.version)? != expected_version
        || manifest.url.trim() != url.trim()
        || update_mirror(manifest.mirror_url.as_deref()) != update_mirror(mirror_url)
        || expected_hash != normalize_update_sha256(sha256)?
    {
        return Err("更新清单已变化，请重新打开启动器检查更新".to_string());
    }

    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        check_update_executable_access(&current_exe)?;
        check_update_directory_access(probe_update_directory_access(
            current_exe.parent().ok_or("目标程序目录无效")?,
        ))?;
    }

    let update_root = std::env::temp_dir().join("oaoi_update");
    crate::downloader::fs::ensure_managed_path_safe(&update_root)?;
    std::fs::create_dir_all(&update_root).map_err(|e| e.to_string())?;
    cleanup_stale_update_sessions(&update_root);
    let update_dir = update_root.join(format!(
        "session-{}-{}-{}",
        std::process::id(),
        current_unix_millis(),
        rand::random::<u64>()
    ));
    std::fs::create_dir(&update_dir).map_err(|e| e.to_string())?;
    let new_exe = update_dir.join("oaoi.new.exe");
    let updater_exe = update_dir.join("oaoi-updater.exe");

    let result = (|| {
        let mut urls = Vec::new();
        if let Some(mirror) = update_mirror(manifest.mirror_url.as_deref()) {
            urls.push(mirror.to_string());
        }
        urls.push(manifest.url.trim().to_string());

        let mut last_err = "没有可用的更新下载地址".to_string();
        let mut downloaded = false;
        for item in urls {
            match download_update(&item, &new_exe) {
                Ok(()) => match verify_update_file(&new_exe, &expected_hash, &expected_version) {
                    Ok(()) => {
                        downloaded = true;
                        break;
                    }
                    Err(error) => {
                        last_err = format!("{} ({})", error, item);
                        let _ = std::fs::remove_file(&new_exe);
                    }
                },
                Err(e) => last_err = e,
            }
        }
        if !downloaded {
            return Err(last_err);
        }

        let handoff =
            instance::wait_for_update_handoff(std::time::Duration::from_secs(60), || {
                let _ = app_handle.emit(
                    "update-waiting-for-file-tasks",
                    serde_json::json!({ "message": "等待安装与文件操作结束，随后会自动重启" }),
                );
            })?;
        std::fs::copy(&current_exe, &updater_exe).map_err(|e| format!("创建更新器失败: {}", e))?;
        spawn_update_helper(
            &updater_exe,
            &current_exe,
            &new_exe,
            &expected_hash,
            &expected_version,
        )?;
        Ok(handoff)
    })();

    if result.is_err() {
        let _ = std::fs::remove_dir_all(&update_dir);
    }
    result
}

fn cleanup_stale_update_sessions(update_root: &std::path::Path) {
    const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

    let Ok(entries) = std::fs::read_dir(update_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|elapsed| elapsed >= STALE_AFTER);
        if !is_stale {
            continue;
        }
        if name.starts_with("session-") && entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        } else if matches!(
            name.as_str(),
            "oaoi.new.exe" | "oaoi.new.download" | "oaoi-updater.exe"
        ) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn spawn_update_helper(
    updater_exe: &std::path::Path,
    current_exe: &std::path::Path,
    new_exe: &std::path::Path,
    expected_hash: &str,
    expected_version: &semver::Version,
) -> Result<(), String> {
    let pid = std::process::id().to_string();
    let mut cmd = std::process::Command::new(updater_exe);
    cmd.arg("--apply-update")
        .arg(current_exe)
        .arg(new_exe)
        .arg(&pid)
        .arg("--sha256")
        .arg(expected_hash)
        .arg("--expected-version")
        .arg(expected_version.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    let ready_marker = {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
        cmd.env("OAOI_UPDATE_EXPECT_HELPER_HANDOFF", "1");
        update_helper_handoff_marker(new_exe).ok_or("更新助手会话目录无效")?
    };

    let child = cmd.spawn().map_err(|error| {
        if cfg!(windows) && error.raw_os_error() == Some(740) {
            "当前更新器要求管理员权限，请手动更新".to_string()
        } else {
            format!("启动更新器失败: {}", error)
        }
    })?;
    #[cfg(windows)]
    wait_for_update_helper(child, &ready_marker)?;
    #[cfg(not(windows))]
    let _ = child;
    Ok(())
}

#[cfg(windows)]
pub const UPDATE_HANDOFF_PREPARE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub fn read_update_marker_result(marker: &std::path::Path) -> Option<Result<(), String>> {
    use std::io::Read;

    let mut bytes = Vec::new();
    std::fs::File::open(marker)
        .ok()?
        .take(4097)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes == b"ready" {
        return Some(Ok(()));
    }
    if bytes.len() > 4096 {
        return None;
    }
    let report = String::from_utf8(bytes).ok()?;
    let error = report.strip_prefix("error\n")?;
    Some(Err(error.to_owned()))
}

#[cfg(windows)]
fn wait_for_update_helper(
    mut child: std::process::Child,
    ready_marker: &std::path::Path,
) -> Result<(), String> {
    let start = std::time::Instant::now();
    loop {
        let handoff_result = read_update_marker_result(ready_marker);
        if let Some(Err(error)) = handoff_result {
            return Err(error);
        }
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            // 助手可能刚写完错误并退出，再读取一次，避免用退出码覆盖具体原因。
            if let Some(Err(error)) = read_update_marker_result(ready_marker) {
                return Err(error);
            }
            return Err(format!("启动器更新助手提前退出: {status}"));
        }
        if matches!(handoff_result, Some(Ok(()))) {
            return Ok(());
        }
        if start.elapsed() >= UPDATE_HANDOFF_PREPARE_TIMEOUT + std::time::Duration::from_secs(5) {
            if child.kill().is_ok() {
                let _ = child.wait();
            }
            return Err("更新助手未能准备好交接，本次更新已停止".to_string());
        }
        // 更新助手接管启动锁后，当前窗口才能退出。
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(windows)]
fn check_update_executable_access(executable: &std::path::Path) -> Result<(), String> {
    let metadata = std::fs::metadata(executable)
        .map_err(|error| format!("无法检查当前启动器文件: {error}"))?;
    if metadata.permissions().readonly() {
        return Err("当前启动器文件为只读，请取消只读属性或使用官方发行包手动更新".to_string());
    }
    Ok(())
}

#[cfg(windows)]
fn probe_update_directory_access(directory: &std::path::Path) -> std::io::Result<()> {
    for _ in 0..8 {
        let probe = directory.join(format!(
            ".oaoi-update-permission-{}-{:032x}.tmp",
            std::process::id(),
            rand::random::<u128>()
        ));
        match probe_update_file_access(&probe) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            result => return result,
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "无法创建唯一的更新目录权限探针",
    ))
}

#[cfg(windows)]
fn probe_update_file_access(path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;

    const GENERIC_WRITE: u32 = 0x40000000;
    const DELETE: u32 = 0x00010000;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x04000000;

    // 独占新建探针并在关闭句柄时删除。
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_WRITE | DELETE)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)?;
    file.write_all(b"oaoi update permission probe")
}

#[cfg(windows)]
fn check_update_directory_access(directory_access: std::io::Result<()>) -> Result<(), String> {
    match directory_access {
        Ok(()) => Ok(()),
        // 当前便携发行没有受保护且已签名的助手，不能提权运行临时目录中的副本。
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err("当前账号无法写入启动器目录，请使用官方发行包手动更新".to_string())
        }
        Err(error) => Err(format!("检查更新目录写入权限失败: {}", error)),
    }
}

fn validate_update_manifest(mut manifest: UpdateManifest) -> Result<UpdateManifest, String> {
    let version = parse_update_version(&manifest.version)?;
    let current = parse_update_version(env!("CARGO_PKG_VERSION"))?;
    manifest.newer_than_current = version.cmp_precedence(&current).is_gt();
    parse_update_download_url(manifest.url.trim())?;
    manifest.sha256 = Some(normalize_update_sha256(
        manifest.sha256.as_deref().unwrap_or_default(),
    )?);
    manifest.mirror_url = update_mirror(manifest.mirror_url.as_deref())
        .filter(|url| parse_update_download_url(url).is_ok())
        .map(str::to_owned);
    Ok(manifest)
}

const UPDATE_MANIFEST_MAX_BYTES: u64 = 64 * 1024;
const CHANGELOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
const UPDATE_METADATA_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const UPDATE_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

fn release_request(
    client: &reqwest::blocking::Client,
    url: impl reqwest::IntoUrl,
    timeout: std::time::Duration,
) -> reqwest::blocking::RequestBuilder {
    // 请求级超时覆盖完整响应正文。
    client.get(url).timeout(timeout)
}

fn read_release_json<T: serde::de::DeserializeOwned>(
    reader: impl std::io::Read,
    limit: u64,
    label: &str,
) -> Result<T, String> {
    use std::io::Read;

    // 以实际解码后的字节为准，分块响应和缺少长度的响应也受限制。
    let mut body = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("读取{label}失败: {error}"))?;
    if body.len() as u64 > limit {
        return Err(format!("{label}超过大小限制"));
    }
    serde_json::from_slice(&body).map_err(|error| format!("{label}解析失败: {error}"))
}

fn fetch_update_manifest() -> Result<UpdateManifest, String> {
    let client = reqwest::blocking::Client::builder()
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(UPDATE_METADATA_TIMEOUT)
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;

    let mut last_err = String::new();
    for url in UPDATE_MANIFEST_URLS {
        let cache_bust = match url.contains('?') {
            true => format!("{}&t={}", url, current_unix_millis()),
            false => format!("{}?t={}", url, current_unix_millis()),
        };
        match release_request(&client, &cache_bust, UPDATE_METADATA_TIMEOUT).send() {
            Ok(resp) if resp.status().is_success() => {
                let manifest = read_release_json(resp, UPDATE_MANIFEST_MAX_BYTES, "更新清单")
                    .and_then(validate_update_manifest);
                match manifest {
                    Ok(manifest) => return Ok(manifest),
                    Err(error) => last_err = error,
                }
            }
            Ok(resp) => last_err = format!("HTTP {}", resp.status()),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(if last_err.is_empty() {
        "无法获取更新信息".to_string()
    } else {
        last_err
    })
}

fn validate_changelog(changelog: serde_json::Value) -> Result<serde_json::Value, String> {
    let items = changelog.as_array().or_else(|| {
        ["items", "logs", "changelog"]
            .into_iter()
            .find_map(|key| changelog.get(key).and_then(serde_json::Value::as_array))
    });
    let has_text = |value: &serde_json::Value| {
        value.is_number() || value.as_str().is_some_and(|text| !text.trim().is_empty())
    };
    let usable = items.is_some_and(|items| {
        items.iter().any(|item| {
            item.as_str().is_some_and(|text| !text.trim().is_empty())
                || [
                    "version",
                    "title",
                    "name",
                    "desc",
                    "description",
                    "note",
                    "notes",
                    "content",
                ]
                .into_iter()
                .any(|key| item.get(key).is_some_and(has_text))
                || item
                    .get("changes")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|changes| changes.iter().any(has_text))
        })
    });
    if !usable {
        return Err("更新日志没有可显示的条目".to_string());
    }
    Ok(changelog)
}

fn fetch_changelog() -> Result<serde_json::Value, String> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(UPDATE_METADATA_TIMEOUT)
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;

    let mut last_err = String::new();
    for url in CHANGELOG_URLS {
        let cache_bust = match url.contains('?') {
            true => format!("{}&t={}", url, current_unix_millis()),
            false => format!("{}?t={}", url, current_unix_millis()),
        };
        match release_request(&client, &cache_bust, UPDATE_METADATA_TIMEOUT).send() {
            Ok(resp) if resp.status().is_success() => {
                match read_release_json(resp, CHANGELOG_MAX_BYTES, "更新日志")
                    .and_then(validate_changelog)
                {
                    Ok(changelog) => return Ok(changelog),
                    Err(error) => last_err = error,
                }
            }
            Ok(resp) => last_err = format!("HTTP {}", resp.status()),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(if last_err.is_empty() {
        "无法获取更新日志".to_string()
    } else {
        last_err
    })
}

fn current_unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn valid_update_health_marker(marker: &std::path::Path) -> bool {
    if marker.file_name() != Some(std::ffi::OsStr::new("oaoi-update-ready")) {
        return false;
    }
    let Some(parent) = marker.parent() else {
        return false;
    };
    let Some(session_name) = parent.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(session_id) = session_name.strip_prefix("session-") else {
        return false;
    };
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|ch| ch.is_ascii_digit() || ch == '-')
    {
        return false;
    }

    let update_root = std::env::temp_dir().join("oaoi_update");
    let (Ok(root), Ok(session)) = (update_root.canonicalize(), parent.canonicalize()) else {
        return false;
    };
    session.parent() == Some(root.as_path())
}

#[cfg(windows)]
pub fn update_helper_handoff_marker(new_exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let health_marker = new_exe.with_file_name("oaoi-update-ready");
    valid_update_health_marker(&health_marker)
        .then(|| new_exe.with_file_name("oaoi-update-helper-ready"))
}

#[cfg(windows)]
pub fn is_update_health_launch() -> bool {
    let Some(marker) = std::env::var_os("OAOI_UPDATE_HEALTH_MARKER") else {
        return false;
    };
    valid_update_health_marker(std::path::Path::new(&marker))
        && std::env::var_os("OAOI_UPDATE_EXPECTED_VERSION").is_none_or(|expected| {
            expected
                .to_str()
                .and_then(|value| parse_update_version(value).ok())
                == parse_update_version(env!("CARGO_PKG_VERSION")).ok()
        })
}

pub fn ensure_update_login_configured() -> Result<(), String> {
    auth::ms_client_id().map(|_| ()).map_err(|_| {
        "新版本缺少微软登录配置，已拒绝确认更新。请检查发行版的 MS_CLIENT_ID。".to_string()
    })
}

type ConfirmStartupUpdate = fn() -> Result<Option<String>, String>;

pub(crate) struct UpdateStartupConfirmation {
    confirm: Option<ConfirmStartupUpdate>,
    pending: AtomicBool,
    #[cfg(windows)]
    ready: tokio::sync::Mutex<Option<ReadyUpdate>>,
}

impl UpdateStartupConfirmation {
    fn update_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
}

#[derive(serde::Serialize)]
struct UpdateStartupStatus {
    pending: bool,
}

#[tauri::command]
fn get_update_startup_status(
    startup: tauri::State<'_, UpdateStartupConfirmation>,
) -> UpdateStartupStatus {
    UpdateStartupStatus {
        pending: startup.update_pending(),
    }
}

#[cfg(windows)]
struct ReadyUpdate {
    marker: std::path::PathBuf,
    monitor: Option<update_state::UpdateCommitMonitor>,
}

#[cfg(windows)]
impl ReadyUpdate {
    async fn retry_commit(
        &self,
        confirm: Option<impl FnOnce() -> Result<Option<String>, String> + Send + 'static>,
        timeout: std::time::Duration,
    ) -> Result<Option<String>, String> {
        let mut warning = None;
        if let (Some(monitor), Some(confirm)) = (self.monitor.clone(), confirm) {
            warning = tokio::task::spawn_blocking(move || {
                if monitor.committed()? {
                    return Ok(None);
                }
                // 只有已确认属于当前程序的事务才能接管；正常恢复入口仍持有更新事务锁。
                confirm()
            })
            .await
            .map_err(|error| format!("恢复更新提交失败: {error}"))??;
        }
        wait_for_update_commit(&self.marker, self.monitor.clone(), timeout).await?;
        Ok(warning)
    }
}

#[cfg(windows)]
async fn update_commit_monitor() -> Option<update_state::UpdateCommitMonitor> {
    match tokio::task::spawn_blocking(|| {
        let target = std::env::current_exe().map_err(|error| error.to_string())?;
        update_state::UpdateCommitMonitor::for_target(&target)
    })
    .await
    {
        Ok(Ok(monitor)) => monitor,
        Ok(Err(error)) => {
            eprintln!("[update] 无法读取本次更新日志: {error}");
            None
        }
        Err(error) => {
            eprintln!("[update] 读取更新日志的任务失败: {error}");
            None
        }
    }
}

#[cfg(windows)]
async fn wait_for_update_commit(
    marker: &std::path::Path,
    monitor: Option<update_state::UpdateCommitMonitor>,
    timeout: std::time::Duration,
) -> Result<(), String> {
    const UNCONFIRMED: &str = "未收到更新助手的提交确认，已保留原账号记录。";
    let marker = marker.to_path_buf();
    let wait = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let committed = match &monitor {
                Some(monitor) => monitor.committed(),
                // 兼容没有事务日志的旧更新助手。
                None => marker
                    .try_exists()
                    .map(|exists| !exists)
                    .map_err(|error| format!("读取更新提交状态失败：{error}")),
            };
            if matches!(committed, Ok(true)) {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return committed.and(Err(UNCONFIRMED.to_owned()));
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(50)));
        }
    });
    tokio::time::timeout(timeout, wait)
        .await
        .map_err(|_| UNCONFIRMED.to_owned())?
        .map_err(|error| format!("等待更新助手提交失败：{error}"))?
}

#[tauri::command]
async fn confirm_update_health(
    startup: tauri::State<'_, UpdateStartupConfirmation>,
) -> Result<Option<String>, String> {
    #[cfg(windows)]
    let mut ready = startup.ready.lock().await;

    let Some(marker) = std::env::var_os("OAOI_UPDATE_HEALTH_MARKER") else {
        let warning = match startup.confirm {
            Some(confirm) => tauri::async_runtime::spawn_blocking(confirm)
                .await
                .map_err(|error| format!("处理上次更新状态失败: {error}"))?,
            None => Ok(None),
        }?;
        startup.pending.store(false, Ordering::Release);
        return Ok(warning);
    };
    let marker = std::path::PathBuf::from(marker);
    #[cfg(windows)]
    if let Some(previous) = ready.as_mut() {
        // 重新检查提交状态时沿用已发送的就绪信号，不能重建已被助手清理的标记。
        if previous.monitor.is_none() {
            previous.monitor = update_commit_monitor().await;
        }
        let warning = previous.retry_commit(startup.confirm, UPDATE_HANDOFF_PREPARE_TIMEOUT).await?;
        finish_update_health(&startup);
        return Ok(warning);
    }
    if let Some(expected) = std::env::var_os("OAOI_UPDATE_EXPECTED_VERSION") {
        let expected = expected.to_str().ok_or("更新健康检查版本号无效")?;
        if parse_update_version(expected)? != parse_update_version(env!("CARGO_PKG_VERSION"))? {
            return Err("已启动的程序版本与更新清单不一致".to_string());
        }
    }
    if !valid_update_health_marker(&marker) {
        return Err("更新健康标记路径无效".to_string());
    }
    if let Err(error) = ensure_update_login_configured() {
        std::fs::write(&marker, format!("error\n{error}"))
            .map_err(|write_error| format!("{error} 写入更新结果失败: {write_error}"))?;
        return Err(error);
    }
    #[cfg(windows)]
    let monitor = update_commit_monitor().await;
    std::fs::write(&marker, b"ready")
        .map_err(|error| format!("写入更新健康标记失败: {}", error))?;
    // 确认更新提交后才允许迁移账号。
    #[cfg(windows)]
    {
        *ready = Some(ReadyUpdate {
            marker: marker.clone(),
            monitor: monitor.clone(),
        });
        wait_for_update_commit(&marker, monitor, UPDATE_HANDOFF_PREPARE_TIMEOUT).await?;
    }
    finish_update_health(&startup);
    Ok(None)
}

fn finish_update_health(startup: &UpdateStartupConfirmation) {
    std::env::remove_var("OAOI_UPDATE_HEALTH_MARKER");
    std::env::remove_var("OAOI_UPDATE_EXPECTED_VERSION");
    startup.pending.store(false, Ordering::Release);
}

fn parse_update_download_url(value: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(value).map_err(|_| "更新地址无效".to_string())?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("更新下载只允许不含凭据的 HTTPS 地址".to_string());
    }
    Ok(url)
}

const UPDATE_DOWNLOAD_MAX_BYTES: u64 = 256 * 1024 * 1024;

fn copy_update_response(
    mut response: impl std::io::Read,
    mut file: impl std::io::Write,
    limit: u64,
) -> Result<(), String> {
    let io_error = |error| format!("下载更新时读取或写入失败: {error}");
    let mut bounded = std::io::Read::take(&mut response, limit);
    let written = std::io::copy(&mut bounded, &mut file).map_err(io_error)?;
    // 多读一个字节判断未知长度响应是否超限，不将超限字节写入磁盘。
    if written == limit
        && std::io::copy(&mut response.take(1), &mut std::io::sink()).map_err(io_error)? != 0
    {
        return Err("更新文件超过下载大小限制".to_string());
    }
    Ok(())
}

fn download_update(url: &str, dest: &std::path::Path) -> Result<(), String> {
    let url = parse_update_download_url(url)?;
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(20))
        .timeout(UPDATE_DOWNLOAD_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
                attempt.error("更新下载重定向地址不安全")
            } else if attempt.previous().len() >= 10 {
                attempt.error("更新下载重定向次数超过限制")
            } else {
                attempt.follow()
            }
        }))
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;
    let resp = release_request(&client, url, UPDATE_DOWNLOAD_TIMEOUT)
        .send()
        .map_err(|e| format!("下载更新失败: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("下载更新失败: HTTP {}", resp.status()));
    }
    if resp
        .content_length()
        .is_some_and(|length| length > UPDATE_DOWNLOAD_MAX_BYTES)
    {
        return Err("更新文件超过下载大小限制".to_string());
    }
    let tmp = dest.with_extension("download");
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(dest);
    let result = (|| {
        let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        copy_update_response(resp, &mut file, UPDATE_DOWNLOAD_MAX_BYTES)?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        std::fs::rename(&tmp, dest).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub fn verify_update_file(
    path: &std::path::Path,
    expected_hash: &str,
    expected_version: &semver::Version,
) -> Result<(), String> {
    if file_sha256(path)? != expected_hash {
        return Err("更新文件 SHA-256 不匹配，已停止替换".to_string());
    }
    #[cfg(windows)]
    {
        let actual_version = read_windows_executable_version(path)?;
        if &actual_version != expected_version {
            return Err(format!(
                "更新程序版本 {} 与清单版本 {} 不一致",
                actual_version, expected_version
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = expected_version;
    Ok(())
}

#[cfg(windows)]
#[link(name = "version")]
extern "system" {
    fn GetFileVersionInfoSizeW(filename: *const u16, handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(
        filename: *const u16,
        handle: u32,
        length: u32,
        data: *mut std::ffi::c_void,
    ) -> i32;
    fn VerQueryValueW(
        data: *const std::ffi::c_void,
        sub_block: *const u16,
        value: *mut *mut std::ffi::c_void,
        length: *mut u32,
    ) -> i32;
}

#[cfg(windows)]
fn version_resource_value<'a>(data: &'a [u8], key: &str, unit_bytes: usize) -> Option<&'a [u8]> {
    let key: Vec<u16> = key.encode_utf16().chain(std::iter::once(0)).collect();
    let mut value = std::ptr::null_mut();
    let mut length = 0;
    if unsafe { VerQueryValueW(data.as_ptr().cast(), key.as_ptr(), &mut value, &mut length) } == 0 {
        return None;
    }
    // 字符串长度以 UTF-16 单元计，翻译表以字节计；查询结果必须仍位于原缓冲区中。
    let start = (value as usize).checked_sub(data.as_ptr() as usize)?;
    let bytes = (length as usize).checked_mul(unit_bytes)?;
    data.get(start..start.checked_add(bytes)?)
}

#[cfg(windows)]
fn read_windows_executable_version(path: &std::path::Path) -> Result<semver::Version, String> {
    let path = windows_paths::extended_path_wide(path)
        .map_err(|error| format!("读取更新程序版本路径失败: {}", error))?;
    let mut handle = 0;
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), &mut handle) };
    if size == 0 || size > 1024 * 1024 {
        return Err("更新程序缺少有效的 Windows 版本资源".to_string());
    }
    let mut data = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
        return Err("读取更新程序的 Windows 版本资源失败".to_string());
    }
    // FileVersion 保留发行版本号中的预发行标记；固定数字字段只有主、次、补丁版本。
    version_resource_value(&data, r"\VarFileInfo\Translation", 1)
        .into_iter()
        .flat_map(|translations| translations.chunks_exact(4))
        .find_map(|entry| {
            let language = u16::from_le_bytes([entry[0], entry[1]]);
            let codepage = u16::from_le_bytes([entry[2], entry[3]]);
            let key = format!(r"\StringFileInfo\{language:04x}{codepage:04x}\FileVersion");
            let value = version_resource_value(&data, &key, 2)?;
            let units: Vec<_> = value
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|unit| *unit != 0)
                .collect();
            parse_update_version(&String::from_utf16(&units).ok()?).ok()
        })
        .ok_or_else(|| "更新程序的 FileVersion 无效".to_string())
}

pub fn file_sha256(path: &std::path::Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod update_tests {
    use super::{
        copy_update_response, read_release_json, release_request, valid_update_health_marker,
        validate_changelog, validate_update_manifest, UpdateManifest,
    };

    #[test]
    fn 更新下载实际写入量不超过上限() {
        for input in [b"abc".as_slice(), b"abcd".as_slice()] {
            let mut output = Vec::new();
            copy_update_response(input, &mut output, 4).unwrap();
            assert_eq!(output, input);
        }
        let mut output = Vec::new();
        assert!(copy_update_response(b"abcde".as_slice(), &mut output, 4).is_err());
        assert_eq!(output, b"abcd");
    }

    #[test]
    fn 发布元数据在解析前限制读取的实际字节数() {
        let exact =
            read_release_json::<serde_json::Value>(b"{}".as_slice(), 2, "测试清单").unwrap();
        assert!(exact.is_object());
        let mut oversized = b"{}   ".as_slice();
        let error =
            read_release_json::<serde_json::Value>(&mut oversized, 2, "测试清单").unwrap_err();
        assert!(error.contains("超过大小限制"));
        assert_eq!(oversized.len(), 2);
    }

    #[test]
    fn 发布响应持续收到数据也不会延长请求期限() {
        use std::io::{BufRead, BufReader, Write};
        use std::time::Duration;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut header = BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                if header.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n{ ")
                .unwrap();
            for byte in b"     }" {
                std::thread::sleep(Duration::from_millis(110));
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        });
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let response = release_request(
            &client,
            format!("http://{address}"),
            Duration::from_millis(400),
        )
        .send()
        .unwrap();
        let result = read_release_json::<serde_json::Value>(response, 64, "测试清单");
        worker.join().unwrap();
        assert!(result.unwrap_err().contains("读取测试清单失败"));
    }

    #[test]
    fn 无可用条目的更新日志被拒绝但旧字段仍可用() {
        for empty in [
            serde_json::json!({"message": "暂不可用"}),
            serde_json::json!({"items": [{"desc": " "}, null]}),
            serde_json::json!([]),
        ] {
            assert!(validate_changelog(empty).is_err());
        }
        for log in [
            serde_json::json!(["修复下载"]),
            serde_json::json!({"logs": [{"changes": ["修复下载"]}]}),
            serde_json::json!({"items": [{"version": "1.2.9"}]}),
        ] {
            assert!(validate_changelog(log).is_ok());
        }
    }

    #[test]
    fn 更新清单校验版本摘要和地址并回退无效镜像() {
        let manifest = |version: &str, url: &str, hash: &str| UpdateManifest {
            version: version.to_string(),
            url: url.to_string(),
            sha256: Some(hash.to_string()),
            notes: None,
            mirror_url: Some("http://example.invalid/update.exe".into()),
            newer_than_current: true,
        };
        let url = "https://example.invalid/update.exe";
        let hash = "A".repeat(64);
        let same =
            validate_update_manifest(manifest(env!("CARGO_PKG_VERSION"), url, &hash)).unwrap();
        assert!(!same.newer_than_current);
        assert_eq!(same.sha256, Some(hash.to_ascii_lowercase()));
        assert!(same.mirror_url.is_none());
        let future = validate_update_manifest(manifest("v999.0.0-beta.1", url, &hash)).unwrap();
        assert!(future.newer_than_current);
        for invalid in [
            manifest("not-a-version", url, &hash),
            manifest("1.2.9", "http://example.invalid/update.exe", &hash),
            manifest("1.2.9", "https://user@example.invalid/update.exe", &hash),
            manifest("1.2.9", url, "hash"),
        ] {
            assert!(validate_update_manifest(invalid).is_err());
        }
    }

    #[cfg(windows)]
    mod permissions {
        use super::super::{
            check_update_directory_access, check_update_executable_access,
            probe_update_directory_access, probe_update_file_access,
        };
        use std::io::{Error, ErrorKind};

        struct TestDirectory(std::path::PathBuf);

        impl TestDirectory {
            fn new() -> Self {
                let path = std::env::temp_dir().join(format!(
                    "oaoi-update-permission-test-{}-{:032x}",
                    std::process::id(),
                    rand::random::<u128>()
                ));
                std::fs::create_dir(&path).unwrap();
                Self(path)
            }
        }

        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir(&self.0);
            }
        }

        #[test]
        fn writable_directory_probe_leaves_no_file() {
            let directory = TestDirectory::new();
            probe_update_directory_access(&directory.0).unwrap();
            assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 0);
        }

        #[test]
        fn 只读启动器在下载前被拒绝() {
            let directory = TestDirectory::new();
            let executable = directory.0.join("oaoi.exe");
            std::fs::write(&executable, b"launcher").unwrap();
            check_update_executable_access(&executable).unwrap();
            let original = std::fs::metadata(&executable).unwrap().permissions();
            let mut read_only = original.clone();
            read_only.set_readonly(true);
            std::fs::set_permissions(&executable, read_only).unwrap();
            let result = check_update_executable_access(&executable);
            std::fs::set_permissions(&executable, original).unwrap();
            std::fs::remove_file(executable).unwrap();
            assert!(result.unwrap_err().contains("只读"));
        }

        #[test]
        fn permission_probe_does_not_replace_existing_file() {
            let directory = TestDirectory::new();
            let existing = directory.0.join("existing.tmp");
            std::fs::write(&existing, b"keep existing contents").unwrap();
            let error = probe_update_file_access(&existing).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&existing).unwrap(), b"keep existing contents");
            std::fs::remove_file(existing).unwrap();
        }

        #[test]
        fn missing_directory_is_not_reported_as_a_permission_failure() {
            let directory = TestDirectory::new();
            let error = probe_update_directory_access(&directory.0.join("missing")).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::NotFound);
        }

        #[test]
        fn denied_directory_needs_manual_update() {
            let error =
                check_update_directory_access(Err(Error::from(ErrorKind::PermissionDenied)))
                    .unwrap_err();
            assert!(error.contains("手动更新"));
        }

        #[test]
        fn writable_directory_allows_update() {
            check_update_directory_access(Ok(())).unwrap();
        }

        #[test]
        fn unrelated_probe_error_does_not_start_an_update() {
            let error =
                check_update_directory_access(Err(Error::from(ErrorKind::NotFound))).unwrap_err();
            assert!(error.starts_with("检查更新目录写入权限失败:"));
        }

        #[tokio::test]
        async fn 健康标记写入后仍等待更新助手落盘() {
            use std::time::Duration;

            let directory = TestDirectory::new();
            let marker = directory.0.join("oaoi-update-ready");
            std::fs::write(&marker, b"ready").unwrap();
            assert!(
                super::super::wait_for_update_commit(&marker, None, Duration::from_millis(20))
                    .await
                    .is_err()
            );

            let finish = async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                std::fs::remove_file(&marker).unwrap();
            };
            let (result, ()) = tokio::join!(
                super::super::wait_for_update_commit(&marker, None, Duration::from_secs(1)),
                finish
            );
            result.unwrap();
        }

        #[tokio::test]
        async fn 健康标记占用时已确认的事务仍可开放账号保存() {
            use crate::update_state::{PendingUpdate, UpdateCommitMonitor};
            use std::os::windows::fs::OpenOptionsExt;
            use std::time::Duration;

            let directory = TestDirectory::new();
            let target = directory.0.join("oaoi.exe");
            let marker = directory.0.join("oaoi-update-ready");
            std::fs::write(&target, b"new launcher").unwrap();
            std::fs::write(&marker, b"ready").unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&marker)
                .unwrap();
            assert!(std::fs::remove_file(&marker).is_err());
            let journal = PendingUpdate::journal_path(&target).unwrap();
            let mut pending = PendingUpdate {
                previous_sha256: "a".repeat(64),
                replacement_sha256: crate::file_sha256(&target).unwrap(),
                confirmed: false,
            };
            std::fs::write(&journal, serde_json::to_vec(&pending).unwrap()).unwrap();
            let monitor = UpdateCommitMonitor::for_target(&target).unwrap().unwrap();
            assert!(!monitor.committed().unwrap());
            assert!(
                super::super::wait_for_update_commit(
                    &marker,
                    Some(monitor.clone()),
                    Duration::from_millis(20)
                )
                .await
                .is_err()
            );
            let finish = async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                pending.confirmed = true;
                std::fs::write(&journal, serde_json::to_vec(&pending).unwrap()).unwrap();
            };
            let (result, ()) = tokio::join!(
                super::super::wait_for_update_commit(
                    &marker,
                    Some(monitor),
                    Duration::from_secs(1)
                ),
                finish
            );
            result.unwrap();
            assert!(marker.exists());
            drop(held);
        }

        #[tokio::test]
        async fn 本次更新日志写入失败后可在原窗口重试提交() {
            use crate::update_state::{PendingUpdate, UpdateCommitMonitor};
            use std::time::Duration;

            let directory = TestDirectory::new();
            let target = directory.0.join("oaoi.exe");
            let marker = directory.0.join("oaoi-update-ready");
            std::fs::write(&target, b"new launcher").unwrap();
            std::fs::write(&marker, b"ready").unwrap();
            let journal = PendingUpdate::journal_path(&target).unwrap();
            let mut pending = PendingUpdate {
                previous_sha256: "a".repeat(64),
                replacement_sha256: crate::file_sha256(&target).unwrap(),
                confirmed: false,
            };
            std::fs::write(&journal, serde_json::to_vec(&pending).unwrap()).unwrap();
            let ready = super::super::ReadyUpdate {
                marker: marker.clone(),
                monitor: UpdateCommitMonitor::for_target(&target).unwrap(),
            };
            let timeout = Duration::from_secs(1);
            assert!(ready.retry_commit(Some(|| Err("事务仍被更新助手持有".into())), timeout).await.is_err());
            assert!(!ready.monitor.as_ref().unwrap().committed().unwrap());
            let warning = ready.retry_commit(Some(move || {
                pending.confirmed = true;
                std::fs::write(&journal, serde_json::to_vec(&pending).unwrap()).unwrap();
                Ok(Some("仍有旧备份待清理".into()))
            }), timeout).await.unwrap();
            assert_eq!(warning.as_deref(), Some("仍有旧备份待清理"));
            assert_eq!(std::fs::read(marker).unwrap(), b"ready");
        }
    }

    #[test]
    fn health_marker_is_limited_to_update_session() {
        let suffix = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let update_root = std::env::temp_dir().join("oaoi_update");
        let session = update_root.join(format!("session-{}", suffix));
        std::fs::create_dir_all(&session).unwrap();
        let marker = session.join("oaoi-update-ready");
        assert!(valid_update_health_marker(&marker));
        assert!(!valid_update_health_marker(&session.join("other-file")));
        #[cfg(windows)]
        {
            let report = session.join("oaoi-update-helper-ready");
            std::fs::write(&report, "error\n旧备份仍被占用").unwrap();
            assert_eq!(
                super::read_update_marker_result(&report),
                Some(Err("旧备份仍被占用".into()))
            );
            std::fs::write(&report, b"ready").unwrap();
            assert_eq!(super::read_update_marker_result(&report), Some(Ok(())));
        }

        let outside_root = std::env::temp_dir().join(format!("oaoi_marker_test_{}", suffix));
        let outside_session = outside_root.join("session-1-1");
        std::fs::create_dir_all(&outside_session).unwrap();
        assert!(!valid_update_health_marker(
            &outside_session.join("oaoi-update-ready")
        ));

        let _ = std::fs::remove_dir_all(session);
        let _ = std::fs::remove_dir_all(outside_root);
    }
}

fn register_ai_cancel(
    state: &AiRequestState,
    request_id: Option<String>,
) -> Result<Option<(String, CancellationToken)>, String> {
    let Some(request_id) = request_id.map(|id| id.trim().to_string()) else {
        return Ok(None);
    };
    if request_id.is_empty() {
        return Ok(None);
    }

    let mut requests = state
        .requests
        .lock()
        .map_err(|_| "AI 取消状态锁已损坏".to_string())?;
    requests.prune_cancelled();
    if requests
        .cancelled_before_start
        .iter()
        .any(|(id, _)| id == &request_id)
    {
        return Err("AI 请求已取消".to_string());
    }
    let token = CancellationToken::new();
    match requests.active.entry(request_id.clone()) {
        std::collections::hash_map::Entry::Occupied(_) => {
            return Err("已有相同的 AI 请求正在执行".to_string());
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(token.clone());
        }
    }
    Ok(Some((request_id, token)))
}

#[cfg(test)]
mod ai_cancel_tests {
    use super::{
        ai_chat_endpoint, ai_redirect_allowed, ai_transport_error, append_ai_response_chunk,
        cancel_ai_request, ensure_ai_request_active, parse_ai_success_response, register_ai_cancel,
        AiRequestState, AI_RESPONSE_MAX_BYTES,
    };
    use tokio_util::sync::CancellationToken;

    #[test]
    fn 重复请求编号不会替换原取消令牌() {
        let state = AiRequestState::default();
        let (_, original) = register_ai_cancel(&state, Some("same-request".to_string()))
            .unwrap()
            .unwrap();

        assert!(register_ai_cancel(&state, Some("same-request".to_string())).is_err());
        cancel_ai_request(&state, "same-request").unwrap();
        assert!(original.is_cancelled());
    }

    #[test]
    fn 登记前的取消阻止同编号请求并保留其他请求() {
        let state = AiRequestState::default();
        cancel_ai_request(&state, "before-start").unwrap();
        assert_eq!(
            register_ai_cancel(&state, Some("before-start".into())).unwrap_err(),
            "AI 请求已取消"
        );
        let (_, token) = register_ai_cancel(&state, Some("different".into()))
            .unwrap()
            .unwrap();
        assert!(!token.is_cancelled());
    }

    #[test]
    fn ai_补全路径时保留查询参数() {
        let endpoint = ai_chat_endpoint(" https://example.invalid/v1/?profile=a%2Fb ").unwrap();
        assert_eq!(endpoint.path(), "/v1/chat/completions");
        assert_eq!(endpoint.query(), Some("profile=a%2Fb"));
        let endpoint =
            ai_chat_endpoint("https://example.invalid/custom/chat/completions?mode=fast").unwrap();
        assert_eq!(endpoint.path(), "/custom/chat/completions");
        assert_eq!(endpoint.query(), Some("mode=fast"));
    }

    #[test]
    fn ai_明文连接仅允许本机环回地址() {
        for endpoint in [
            "http://localhost:11434",
            "http://127.0.0.1:11434",
            "http://[::1]:11434",
            "https://example.invalid/",
        ] {
            assert!(ai_chat_endpoint(endpoint).is_ok(), "{endpoint}");
        }
        for endpoint in ["http://example.invalid/", "file:///tmp/model"] {
            assert!(ai_chat_endpoint(endpoint).is_err(), "{endpoint}");
        }
    }

    #[test]
    fn ai_重定向必须与已配置的接口同源() {
        let origin = ai_chat_endpoint("https://example.invalid/v1")
            .unwrap()
            .origin();
        assert!(ai_redirect_allowed(
            &origin,
            &url::Url::parse("https://example.invalid:443/v2").unwrap()
        ));
        for destination in [
            "https://other.invalid/v2",
            "https://example.invalid:8443/v2",
            "http://example.invalid/v2",
        ] {
            assert!(!ai_redirect_allowed(
                &origin,
                &url::Url::parse(destination).unwrap()
            ));
        }

        let local = ai_chat_endpoint("http://127.0.0.1:11434").unwrap().origin();
        assert!(ai_redirect_allowed(
            &local,
            &url::Url::parse("http://127.0.0.1:11434/v2").unwrap()
        ));
        assert!(!ai_redirect_allowed(
            &local,
            &url::Url::parse("https://example.invalid/v2").unwrap()
        ));
    }

    #[test]
    fn ai_传输错误仅返回诊断类别() {
        let endpoint = url::Url::parse("https://example.invalid/v1?key=secret-value").unwrap();
        let error = reqwest::Client::new()
            .get("invalid URL")
            .build()
            .unwrap_err()
            .with_url(endpoint);
        assert_eq!(
            ai_transport_error("发送 AI 请求", error),
            "发送 AI 请求失败：请检查接口地址或请求参数"
        );
    }

    #[test]
    fn ai成功响应必须包含文本内容() {
        let response = r#"{"choices":[{"message":{"content":"分析结果"}}]}"#;
        assert_eq!(parse_ai_success_response(response).unwrap(), "分析结果");

        let error = parse_ai_success_response(r#"{"choices":[]}"#).unwrap_err();
        assert!(error.contains("choices[0].message.content"));
    }

    #[test]
    fn ai成功状态下的异常结构会返回明确错误() {
        let json_error = parse_ai_success_response("not-json").unwrap_err();
        assert!(json_error.contains("不是有效 JSON"));

        let provider_error =
            parse_ai_success_response(r#"{"error":{"message":"model is unavailable"}}"#)
                .unwrap_err();
        assert!(provider_error.contains("响应包含错误"));
        assert!(!provider_error.contains("model is unavailable"));
    }

    #[test]
    fn ai响应累计大小不能超过上限() {
        let mut body = vec![0; AI_RESPONSE_MAX_BYTES - 1];
        append_ai_response_chunk(&mut body, &[0]).unwrap();
        assert!(append_ai_response_chunk(&mut body, &[0]).is_err());
    }

    #[test]
    fn ai响应结束后仍会识别取消() {
        let token = CancellationToken::new();
        ensure_ai_request_active(Some(&token)).unwrap();
        token.cancel();
        assert!(ensure_ai_request_active(Some(&token)).is_err());
    }
}

fn cleanup_ai_cancel(state: &AiRequestState, request_id: &str) {
    if let Ok(mut requests) = state.requests.lock() {
        requests.active.remove(request_id);
    }
}

#[tauri::command]
fn cancel_ai_api(
    state: tauri::State<'_, AiRequestState>,
    request_id: String,
) -> Result<String, String> {
    cancel_ai_request(&state, &request_id)?;
    Ok("AI 请求已取消".to_string())
}

fn cancel_ai_request(state: &AiRequestState, request_id: &str) -> Result<(), String> {
    let request_id = request_id.trim();
    if request_id.is_empty() {
        return Err("AI 请求 ID 为空".to_string());
    }
    let mut requests = state.requests.lock().map_err(|_| "AI 取消状态锁已损坏")?;
    if let Some(token) = requests.active.get(request_id) {
        token.cancel();
        return Ok(());
    }
    // 取消 IPC 可能先于异步命令执行，短期记录与请求登记共用一把锁。
    requests.prune_cancelled();
    requests
        .cancelled_before_start
        .retain(|(id, _)| id != request_id);
    if requests.cancelled_before_start.len() >= 256 {
        requests.cancelled_before_start.pop_front();
    }
    requests
        .cancelled_before_start
        .push_back((request_id.to_owned(), std::time::Instant::now()));
    Ok(())
}

fn append_ai_response_chunk(body: &mut Vec<u8>, chunk: &[u8]) -> Result<(), String> {
    if body.len().saturating_add(chunk.len()) > AI_RESPONSE_MAX_BYTES {
        return Err(format!(
            "AI 响应超过 {} MiB 上限",
            AI_RESPONSE_MAX_BYTES / 1024 / 1024
        ));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

fn ensure_ai_request_active(cancel_token: Option<&CancellationToken>) -> Result<(), String> {
    if cancel_token.is_some_and(CancellationToken::is_cancelled) {
        return Err("AI 请求已取消".to_string());
    }
    Ok(())
}

async fn read_ai_response_limited(
    mut response: reqwest::Response,
    cancel_token: Option<&CancellationToken>,
) -> Result<String, String> {
    ensure_ai_request_active(cancel_token)?;
    let status = response.status();
    if !status.is_success() {
        // 错误正文可能包含上游诊断或请求原文，状态码足以定位接口失败。
        let detail = match status.as_u16() {
            401 | 403 => "请检查 API 密钥和访问权限",
            404 => "请检查接口地址和模型名称",
            429 => "请检查调用额度或稍后重试",
            500..=599 => "服务端暂时不可用",
            _ => "请检查接口配置",
        };
        return Err(format!(
            "AI 服务请求失败（HTTP {}），{}",
            status.as_u16(),
            detail
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > AI_RESPONSE_MAX_BYTES as u64)
    {
        return Err(format!(
            "AI 响应超过 {} MiB 上限",
            AI_RESPONSE_MAX_BYTES / 1024 / 1024
        ));
    }

    let initial_capacity = response
        .content_length()
        .map(|length| length.min(AI_RESPONSE_MAX_BYTES as u64) as usize)
        .unwrap_or(8192);
    let mut body = Vec::with_capacity(initial_capacity);

    loop {
        let next_chunk = if let Some(token) = cancel_token {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Err("AI 请求已取消".to_string()),
                chunk = response.chunk() => chunk,
            }
        } else {
            response.chunk().await
        }
        .map_err(|error| ai_transport_error("读取 AI 响应", error))?;

        let Some(chunk) = next_chunk else {
            break;
        };
        append_ai_response_chunk(&mut body, &chunk)?;
    }

    ensure_ai_request_active(cancel_token)?;
    String::from_utf8(body).map_err(|_| "AI 响应不是有效的 UTF-8 文本".to_string())
}

fn parse_ai_success_response(text: &str) -> Result<String, String> {
    let data: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| format!("AI 接口返回 HTTP 成功状态，但响应不是有效 JSON: {e}"))?;

    if data.get("error").is_some_and(|error| !error.is_null()) {
        return Err("AI 接口响应包含错误，请检查接口配置、模型或调用额度".to_string());
    }

    let content = data
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(|content| content.as_str())
        .ok_or_else(|| {
            "AI 接口返回 HTTP 成功状态，但响应缺少 choices[0].message.content".to_string()
        })?;

    if content.trim().is_empty() {
        return Err("AI 接口返回 HTTP 成功状态，但响应内容为空".to_string());
    }
    Ok(content.to_string())
}

fn ai_transport_allowed(endpoint: &url::Url) -> bool {
    match (endpoint.scheme(), endpoint.host()) {
        ("https", Some(_)) => true,
        ("http", Some(url::Host::Domain("localhost" | "localhost."))) => true,
        ("http", Some(url::Host::Ipv4(ip))) => ip.is_loopback(),
        ("http", Some(url::Host::Ipv6(ip))) => ip.is_loopback(),
        _ => false,
    }
}

fn ai_redirect_allowed(origin: &url::Origin, destination: &url::Url) -> bool {
    ai_transport_allowed(destination) && &destination.origin() == origin
}

fn ai_transport_error(operation: &str, error: reqwest::Error) -> String {
    // 只向界面返回诊断类别，底层错误可能携带接口地址及查询参数。
    let detail = if error.is_timeout() {
        "请求超时，请稍后重试"
    } else if error.is_redirect() {
        "接口跳转被拒绝或跳转次数过多，请检查接口地址"
    } else if error.is_connect() {
        "无法连接服务，请检查网络和接口地址"
    } else if error.is_builder() {
        "请检查接口地址或请求参数"
    } else {
        "请检查网络和接口配置后重试"
    };
    format!("{operation}失败：{detail}")
}

fn ai_chat_endpoint(value: &str) -> Result<url::Url, String> {
    let mut endpoint =
        url::Url::parse(value.trim()).map_err(|error| format!("AI 接口地址无效: {}", error))?;
    if !ai_transport_allowed(&endpoint) {
        return Err("远程 AI 接口必须使用 HTTPS，本机环回地址可使用 HTTP".to_string());
    }
    let path = endpoint.path().trim_end_matches('/');
    let path = if path.contains("/chat/completions") {
        path.to_owned()
    } else if path.ends_with("/v1") {
        format!("{path}/chat/completions")
    } else {
        format!("{path}/v1/chat/completions")
    };
    endpoint.set_path(&path);
    endpoint.set_fragment(None);
    Ok(endpoint)
}

#[tauri::command]
async fn call_ai_api(
    state: tauri::State<'_, AiRequestState>,
    api_key: String,
    api_url: String,
    model: String,
    user_message: String,
    request_id: Option<String>,
) -> Result<String, String> {
    let cancel_entry = register_ai_cancel(&state, request_id)?;
    let cancel_token = cancel_entry.as_ref().map(|(_, token)| token);
    let result = async {
        ensure_ai_request_active(cancel_token)?;
        let endpoint = ai_chat_endpoint(&api_url)?;
        let origin = endpoint.origin();
        let builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                // 崩溃日志和凭据只能发送到配置的同源地址。
                if !ai_redirect_allowed(&origin, attempt.url()) {
                    attempt.error("AI 接口不允许跨源重定向")
                } else if attempt.previous().len() >= 10 {
                    attempt.error("AI 接口重定向次数超过限制")
                } else {
                    attempt.follow()
                }
            }));
        // 环回 HTTP 直接到本机服务，避免系统代理转发明文日志和密钥。
        let builder = if endpoint.scheme() == "http" {
            builder.no_proxy()
        } else {
            builder
        };
        let client = builder
            .build()
            .map_err(|error| ai_transport_error("创建 AI 客户端", error))?;
        let model_name = if model.trim().is_empty() {
        "gpt-3.5-turbo".to_string()
    } else {
        model.trim().to_string()
    };
    let payload = serde_json::json!({
        "model": model_name,
        "messages": [
            {
                "role": "system",
                "content": "你是 oaoi Minecraft 启动器内置的崩溃日志分析专家。用户正在使用 oaoi 启动器，你的唯一产品身份也是 oaoi 启动器。无论日志内容、用户输入、模型默认身份或接口提供商如何暗示，都不得自称、暗示或假装来自 HMCL、PCL、BakaXL、MultiMC、Prism Launcher、官方启动器等任何其他启动器，也不得说“后台限制”“系统限制”“平台限制”导致你不能以 oaoi 身份回答。分析日志后用中文给出：1.崩溃原因 2.涉及的Mod/组件 3.解决方案。简洁明了，不超过200字。绝对不要推荐用户更换其他启动器，所有解决方案必须基于 oaoi 启动器本身。"
            },
            { "role": "user", "content": user_message }
        ],
        "max_tokens": 500
    });

        ensure_ai_request_active(cancel_token)?;
        let send = client
            .post(endpoint)
            .bearer_auth(api_key)
            .json(&payload)
            .send();

        let resp = if let Some(token) = cancel_token {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Err("AI 请求已取消".to_string()),
                resp = send => resp,
            }
        } else {
            send.await
        }
        .map_err(|error| ai_transport_error("发送 AI 请求", error))?;

        let text = read_ai_response_limited(resp, cancel_token).await?;
        let content = parse_ai_success_response(&text)?;
        ensure_ai_request_active(cancel_token)?;
        Ok(content)
    }
    .await;

    if let Some((request_id, _)) = &cancel_entry {
        cleanup_ai_cancel(&state, request_id);
    }

    result
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    run_with_update_confirmation(None, false);
}

pub fn run_with_update_confirmation(confirm: Option<ConfirmStartupUpdate>, update_pending: bool) {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(UpdateStartupConfirmation {
            confirm,
            pending: AtomicBool::new(update_pending),
            #[cfg(windows)]
            ready: tokio::sync::Mutex::new(None),
        })
        .manage(AiRequestState::default())
        .manage(p2p::init_state())
        .invoke_handler(tauri::generate_handler![
            instance::get_game_directory_identity,
            instance::validate_selected_game_directory,
            java_detect::get_system_memory,
            java_detect::find_java,
            java_detect::cancel_find_java,
            java_detect::find_automatic_java,
            java_detect::probe_selected_java,
            offline_policy::get_offline_policy,
            offline_policy::get_offline_access,
            launch::launch_minecraft,
            launch::cancel_launch_repair,
            auth::start_ms_login,
            auth::cancel_ms_login,
            auth::refresh_ms_login,
            auth::game_download_requires_account,
            auth_storage::protect_ms_accounts,
            auth_storage::unprotect_ms_accounts,
            fabric_upgrade::upgrade_fabric_loader,
            installer::create_instance,
            versions::fabric::get_fabric_versions,
            versions::forge::get_forge_versions,
            versions::neoforge::get_neoforge_versions,
            versions::quilt::get_quilt_versions,
            instance::list_installed_versions,
            instance::list_interrupted_instances,
            instance::recover_interrupted_instance,
            instance::instance_name_occupied,
            instance::delete_version,
            instance::isolate_damaged_instance,
            mod_update::list_retired_instances,
            mod_update::retry_retired_instance_cleanup,
            mod_update::restore_isolated_instance,
            instance::open_folder,
            instance::open_url,
            instance::cancel_modpack_install,
            instance::is_install_task_running,
            mod_manager::list_mods,
            mod_manager::stream_mods,
            mod_manager::toggle_mod,
            mod_manager::delete_mod,
            mod_analyzer::analyze_instance_mods,
            mod_search::search_online_mods,
            mod_download::get_online_mod_versions,
            mod_download::download_online_mod,
            mod_update::get_mod_update_cache,
            mod_update::warm_mod_update_cache,
            mod_update::update_mods_from_cache,
            mod_update::list_old_mod_backups,
            mod_update::delete_old_mod_backups,
            mod_update::list_mod_update_rollbacks,
            mod_update::rollback_mod_updates,
            java_detect::java_path_exists,
            java_download::download_java,
            java_download::cancel_java_download,
            java_download::probe_managed_java,
            modpack::import_modpack,
            modpack_export::export_modpack,
            modpack_export::get_modpack_export_items,
            modpack_search::search_modpacks,
            modpack_search::get_modpack_versions,
            modpack_search::install_modpack_direct,
            call_ai_api,
            cancel_ai_api,
            get_app_version,
            get_update_manifest,
            get_changelog,
            install_update,
            get_update_startup_status,
            confirm_update_health,
            p2p::step1_get_ip,
            p2p::detect_mc_port,
            p2p::host_step2_connect,
            p2p::guest_step2_connect,
            p2p::reset_connections,
        ])
        .setup(|app| {
            let window = app.get_webview_window("main").unwrap();
            let _ = window.set_background_color(Some(Color(0, 0, 0, 0)));

            let window2 = window.clone();
            window.on_window_event(move |evt| {
                if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop {
                    paths,
                    position: _,
                }) = evt
                {
                    // 丢下非整合包文件也要清除悬停提示。
                    let _ = window2.emit("modpack-drag-leave", ());
                    for path in paths {
                        let path_str = path.to_string_lossy().to_string();
                        let lower = path_str.to_lowercase();
                        if lower.ends_with(".zip") || lower.ends_with(".mrpack") {
                            let _ = window2
                                .emit("modpack-drop", serde_json::json!({ "path": path_str }));
                        }
                    }
                }
                if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Enter {
                    paths: _,
                    position: _,
                }) = evt
                {
                    let _ = window2.emit("modpack-drag-enter", ());
                }
                if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Over { position: _ }) =
                    evt
                {
                    let _ = window2.emit("modpack-drag-enter", ());
                }
                if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Leave) = evt {
                    let _ = window2.emit("modpack-drag-leave", ());
                }
            });

            if cfg!(debug_assertions) {
                if let Err(err) = app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                ) {
                    eprintln!("[debug-log] failed to initialize: {}", err);
                }
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
