use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::downloader::pool::ConnectionPool;
use crate::downloader::DownloadManager;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InstallStopReason {
    UserCancelled,
    Failed(String),
}

#[derive(Default)]
struct FileTaskState {
    active: usize,
    handing_off: bool,
}

#[derive(Default)]
struct FileTaskGate {
    state: Mutex<FileTaskState>,
    drained: Condvar,
}

pub(crate) struct FileTaskGuard<'a>(&'a FileTaskGate);
pub(crate) struct UpdateHandoffGuard<'a>(&'a FileTaskGate);

impl FileTaskGate {
    fn begin(&self) -> Result<FileTaskGuard<'_>, String> {
        let mut state = self.state.lock().map_err(|_| "文件任务状态锁已损坏")?;
        if state.handing_off {
            return Err("启动器正在等待更新重启，暂时不能开始新的文件操作".to_string());
        }
        state.active += 1;
        Ok(FileTaskGuard(self))
    }

    fn wait_for_handoff(
        &self,
        timeout: Duration,
        on_wait: impl FnOnce(),
    ) -> Result<UpdateHandoffGuard<'_>, String> {
        let mut state = self.state.lock().map_err(|_| "文件任务状态锁已损坏")?;
        if state.handing_off {
            return Err("已有更新正在准备重启".to_string());
        }
        // 与任务登记共用状态锁，等旧操作退出期间也不能插入新的写入任务。
        state.handing_off = true;
        let guard = UpdateHandoffGuard(self);
        if state.active == 0 {
            return Ok(guard);
        }
        drop(state);
        on_wait();

        let state = self.state.lock().map_err(|_| "文件任务状态锁已损坏")?;
        let (state, _) = self
            .drained
            .wait_timeout_while(state, timeout, |current| current.active != 0)
            .map_err(|_| "文件任务状态锁已损坏")?;
        let ready = state.active == 0;
        drop(state);
        if !ready {
            return Err("仍有文件操作正在运行，请等待完成后重试更新".to_string());
        }
        Ok(guard)
    }
}

impl Drop for FileTaskGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.active -= 1;
            if state.active == 0 {
                self.0.drained.notify_all();
            }
        }
    }
}

impl Drop for UpdateHandoffGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.handing_off = false;
        }
    }
}

fn file_task_gate() -> &'static FileTaskGate {
    static GATE: OnceLock<FileTaskGate> = OnceLock::new();
    GATE.get_or_init(FileTaskGate::default)
}

pub(crate) fn begin_file_task() -> Result<FileTaskGuard<'static>, String> {
    file_task_gate().begin()
}

pub(crate) fn wait_for_update_handoff(
    timeout: Duration,
    on_wait: impl FnOnce(),
) -> Result<UpdateHandoffGuard<'static>, String> {
    file_task_gate().wait_for_handoff(timeout, on_wait)
}

struct InstallCancelState {
    flag: Arc<AtomicBool>,
    cancellation: tokio_util::sync::CancellationToken,
    reason: Option<InstallStopReason>,
    progress_id: Option<String>,
    requested_game_dir: Option<String>,
    committing: bool,
    pending_instance: Option<String>,
    _activity: FileTaskGuard<'static>,
}

impl InstallCancelState {
    fn new(
        activity: FileTaskGuard<'static>,
        progress_id: Option<&str>,
        requested_game_dir: Option<&str>,
    ) -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            cancellation: tokio_util::sync::CancellationToken::new(),
            reason: None,
            progress_id: progress_id
                .filter(|id| !id.trim().is_empty())
                .map(str::to_owned),
            requested_game_dir: requested_game_dir.map(str::to_owned),
            committing: false,
            pending_instance: None,
            _activity: activity,
        }
    }
}

fn install_cancel() -> &'static Mutex<HashMap<String, InstallCancelState>> {
    static INSTANCE: OnceLock<Mutex<HashMap<String, InstallCancelState>>> = OnceLock::new();
    INSTANCE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn install_download_managers() -> &'static Mutex<HashMap<String, Vec<(u64, DownloadManager)>>> {
    static INSTANCE: OnceLock<Mutex<HashMap<String, Vec<(u64, DownloadManager)>>>> =
        OnceLock::new();
    INSTANCE.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_DOWNLOAD_MANAGER_ID: AtomicU64 = AtomicU64::new(1);
const SCOPED_TASK_SEPARATOR: char = '\u{1f}';
const CASE_SENSITIVE_TASK_PREFIX: &str = "case-sensitive:";
const DELETE_TASK_PREFIX: &str = "__oaoi_delete_version__:";

pub struct DownloadManagerRegistration {
    name: String,
    id: u64,
}

/// 游戏目录键只用于区分进程内任务。
pub fn normalized_game_dir_task_key(game_dir: &str) -> String {
    normalized_path_task_key(&resolve_game_dir(game_dir))
}

/// 按已有父目录规范化路径，使目录创建前后的任务键一致。
pub(crate) fn normalized_path_task_key(path: &Path) -> String {
    let canonical = canonical_task_path(path);
    #[cfg(windows)]
    return windows_task_path_key(&canonical, windows_directory_case_sensitive);
    #[cfg(not(windows))]
    return task_path_text(&canonical);
}

pub(crate) fn canonical_task_path(path: &Path) -> PathBuf {
    let lexical = lexical_task_path(path);
    let mut ancestor = lexical.as_path();
    let mut missing = Vec::new();
    loop {
        if let Ok(mut canonical) = ancestor.canonicalize() {
            for component in missing.iter().rev() {
                canonical.push(component);
            }
            return canonical;
        }
        let (Some(name), Some(parent)) = (ancestor.file_name(), ancestor.parent()) else {
            return lexical;
        };
        missing.push(name.to_os_string());
        ancestor = parent;
    }
}

fn lexical_task_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut lexical = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                lexical.pop();
            }
            other => lexical.push(other.as_os_str()),
        }
    }
    lexical
}

#[cfg(windows)]
#[derive(Default)]
pub(crate) struct BatchTaskPathKeys {
    parents: HashMap<PathBuf, PathBuf>,
    case_sensitive: HashMap<PathBuf, Option<bool>>,
}

#[cfg(windows)]
impl BatchTaskPathKeys {
    pub(crate) fn key(&mut self, path: &Path) -> String {
        let lexical = lexical_task_path(path);
        let canonical = lexical.canonicalize().unwrap_or_else(|_| {
            let (Some(parent), Some(name)) = (lexical.parent(), lexical.file_name()) else {
                return lexical.clone();
            };
            // 目标及各辅助文件通常尚未存在。共用父目录的真实路径，但仍单独解析已存在的文件别名。
            let parent = self
                .parents
                .entry(parent.to_path_buf())
                .or_insert_with(|| canonical_task_path(parent));
            parent.join(name)
        });
        windows_task_path_key(&canonical, |directory| {
            *self
                .case_sensitive
                .entry(directory.to_path_buf())
                .or_insert_with(|| windows_directory_case_sensitive(directory))
        })
    }
}

fn task_path_text(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

#[cfg(windows)]
fn windows_task_path_key(
    path: &Path,
    mut directory_case_sensitive: impl FnMut(&Path) -> Option<bool>,
) -> String {
    use std::path::Component;
    let mut parent = PathBuf::new();
    let mut keyed = PathBuf::new();
    let mut case_sensitive = false;
    let mut has_case_sensitive_parent = false;
    for component in path.components() {
        let original = component.as_os_str();
        if matches!(component, Component::Normal(_)) {
            // 只由直接父目录的大小写语义决定该路径分量是否可折叠。
            case_sensitive = directory_case_sensitive(&parent).unwrap_or(case_sensitive);
            if case_sensitive {
                has_case_sensitive_parent = true;
                keyed.push(original);
            } else {
                keyed.push(windows_ordinal_case_key(&original.to_string_lossy()));
            }
        } else {
            keyed.push(windows_ordinal_case_key(&original.to_string_lossy()));
        }
        parent.push(original);
    }
    let value = task_path_text(&keyed);
    let key = if let Some(unc) = value.strip_prefix("//?/UNC/") {
        format!("//{}", unc)
    } else {
        value.strip_prefix("//?/").unwrap_or(&value).to_string()
    };
    if has_case_sensitive_parent {
        // 敏感目录也不能误用曾为两个真实路径共用的旧折叠键。
        format!("case-sensitive:{key}")
    } else {
        key
    }
}

#[cfg(windows)]
fn windows_directory_case_sensitive(path: &Path) -> Option<bool> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandleEx(
            file: std::os::windows::io::RawHandle,
            class: i32,
            info: *mut std::ffi::c_void,
            bytes: u32,
        ) -> i32;
    }
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
    const FILE_CASE_SENSITIVE_INFO: i32 = 23;
    const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 1;

    let directory = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut flags = 0u32;
    let result = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FILE_CASE_SENSITIVE_INFO,
            (&mut flags as *mut u32).cast(),
            std::mem::size_of_val(&flags) as u32,
        )
    };
    (result != 0).then_some(flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR != 0)
}

/// 前端实例设置复用后端目录身份，避免 JavaScript Unicode 转换合并不同路径。
#[tauri::command]
pub async fn get_game_directory_identity(game_dir: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || game_directory_identity(&game_dir))
        .await
        .map_err(|error| format!("查询游戏目录身份失败: {}", error))?
}

fn game_directory_identity(game_dir: &str) -> Result<String, String> {
    if game_dir.trim().is_empty() {
        return Err("游戏目录不能为空".to_string());
    }
    Ok(normalized_game_dir_task_key(game_dir))
}

fn versions_names_are_case_sensitive(game_root: &Path) -> bool {
    #[cfg(windows)]
    {
        // versions 还未创建时沿用最近已存在父级的默认大小写语义。
        versions_dir(game_root)
            .ancestors()
            .find_map(windows_directory_case_sensitive)
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let _ = game_root;
        true
    }
}

pub fn scoped_task_key(game_dir: &str, display_name: &str) -> String {
    let root = resolve_game_dir(game_dir);
    let directory = normalized_path_task_key(&root);
    format!("{directory}{SCOPED_TASK_SEPARATOR}{}", relative_instance_key(&root, display_name))
}

pub(crate) fn relative_instance_key(root: &Path, name: &str) -> String {
    // 锁文件已经位于游戏根目录内，使用相对作用域才能让本机盘符和另一台电脑的 UNC 共用它。
    if cfg!(windows) && versions_names_are_case_sensitive(root) {
        format!("{CASE_SENSITIVE_TASK_PREFIX}{name}")
    } else {
        normalized_task_display_name(name)
    }
}

#[cfg(windows)]
pub(crate) fn folded_scoped_task_key(game_dir: &str, display_name: &str) -> String {
    let directory = normalized_game_dir_task_key(game_dir);
    let display_name = windows_ordinal_case_key(display_name);
    format!("{directory}{SCOPED_TASK_SEPARATOR}{display_name}")
}

pub(crate) fn instance_storage_key(game_root: &Path, name: &str) -> String {
    #[cfg(windows)]
    if versions_names_are_case_sensitive(game_root) {
        use sha2::{Digest, Sha256};
        // 独立子目录隔离新旧路径，也避免旧实例名碰巧与哈希文件名相同。
        return format!("case-sensitive/{:x}", Sha256::digest(name.as_bytes()));
    }
    let _ = game_root;
    crate::modpack_sources::safe_index_name(name)
}

pub(crate) fn legacy_instance_storage_key(game_root: &Path, name: &str) -> Option<String> {
    #[cfg(windows)]
    if versions_names_are_case_sensitive(game_root) {
        let versions = versions_dir(game_root);
        let target = versions.join(name);
        ensure_no_redirect_components(&target).ok()?;
        if !target.is_dir() {
            return None;
        }
        let folded = windows_ordinal_case_key(name);
        let mut exact_owner = false;
        for entry in std::fs::read_dir(&versions).ok()? {
            let file_name = entry.ok()?.file_name();
            let sibling = file_name.to_string_lossy();
            if windows_ordinal_case_key(&sibling) == folded {
                if sibling != name {
                    // 旧文件的 Windows 名称可能同时对应多个实例，不能推断归属。
                    return None;
                }
                exact_owner = true;
            }
        }
        return exact_owner.then(|| crate::modpack_sources::safe_index_name(name));
    }
    let _ = (game_root, name);
    None
}

#[cfg(windows)]
pub(crate) fn legacy_scoped_task_key(game_dir: &str, display_name: &str) -> String {
    let path = canonical_task_path(&resolve_game_dir(game_dir));
    let directory = windows_task_path_key(&path, |_| Some(false));
    let display_name = windows_ordinal_case_key(display_name);
    format!("{directory}{SCOPED_TASK_SEPARATOR}{display_name}")
}

#[cfg(windows)]
pub(crate) fn windows_ordinal_case_key(value: &str) -> String {
    #[link(name = "ntdll")]
    extern "system" {
        fn RtlUpcaseUnicodeChar(source: u16) -> u16;
    }

    // 使用 Windows 文件名的逐 UTF-16 单元大写表，避免 Unicode 转换合并 K/K 或展开字符。
    let folded: Vec<u16> = value
        .encode_utf16()
        .map(|unit| unsafe { RtlUpcaseUnicodeChar(unit) })
        .collect();
    String::from_utf16_lossy(&folded)
}

fn normalized_task_display_name(display_name: &str) -> String {
    #[cfg(windows)]
    {
        windows_ordinal_case_key(display_name)
    }
    #[cfg(not(windows))]
    {
        display_name.to_string()
    }
}

pub(crate) fn relative_task_scope(task_key: &str) -> &str {
    task_key.rsplit_once(SCOPED_TASK_SEPARATOR).map(|(_, name)| name).unwrap_or(task_key)
}

fn scoped_task_display_name(task_key: &str) -> &str {
    let scoped_name = relative_task_scope(task_key);
    scoped_name
        .strip_prefix(CASE_SENSITIVE_TASK_PREFIX)
        .unwrap_or(scoped_name)
}

impl Drop for DownloadManagerRegistration {
    fn drop(&mut self) {
        if let Ok(mut managers) = install_download_managers().lock() {
            if let Some(items) = managers.get_mut(&self.name) {
                items.retain(|(id, _)| *id != self.id);
                if items.is_empty() {
                    managers.remove(&self.name);
                }
            }
        }
    }
}

/// 注册一个不允许同名并发的安装任务。
pub fn try_register_cancel(name: &str) -> Result<Arc<AtomicBool>, String> {
    try_register_cancel_for_progress(name, None, None)
}

pub(crate) fn try_register_cancel_for_progress(
    name: &str,
    progress_id: Option<&str>,
    requested_game_dir: Option<&str>,
) -> Result<Arc<AtomicBool>, String> {
    let activity = begin_file_task()?;
    let mut tasks = install_cancel().lock().unwrap();
    if tasks.contains_key(name) {
        return Err(format!("已有同名安装任务正在运行: {}", name));
    }
    if let Some((game_key, _)) = name.rsplit_once(SCOPED_TASK_SEPARATOR) {
        if tasks.keys().any(|key| {
            key.rsplit_once(SCOPED_TASK_SEPARATOR)
                .is_some_and(|(scope, _)| {
                    scope == game_key
                        && scoped_task_display_name(key)
                            .get(..DELETE_TASK_PREFIX.len())
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(DELETE_TASK_PREFIX))
                })
        }) {
            return Err("当前游戏目录正在删除版本，暂时不能开始新任务".to_string());
        }
    }
    let state = InstallCancelState::new(activity, progress_id, requested_game_dir);
    let flag = state.flag.clone();
    tasks.insert(name.to_string(), state);
    Ok(flag)
}

fn try_register_delete_task(game_dir: &str, version_name: &str) -> Result<String, String> {
    let activity = begin_file_task()?;
    let game_key = normalized_game_dir_task_key(game_dir);
    let game_prefix = format!("{}{}", game_key, SCOPED_TASK_SEPARATOR);
    let task_key = scoped_task_key(game_dir, &format!("{}{}", DELETE_TASK_PREFIX, version_name));
    let mut tasks = install_cancel()
        .lock()
        .map_err(|_| "安装任务状态锁已损坏".to_string())?;
    if tasks.keys().any(|key| key.starts_with(&game_prefix)) {
        return Err("当前游戏目录仍有安装、下载或更新任务，完成后才能删除版本".to_string());
    }
    tasks.insert(task_key.clone(), InstallCancelState::new(activity, None, None));
    Ok(task_key)
}

pub fn is_cancelled(name: &str) -> bool {
    install_cancel()
        .lock()
        .unwrap()
        .get(name)
        .map_or(false, |state| state.flag.load(Ordering::Relaxed))
}

pub fn install_cancel_flag(name: &str) -> Option<Arc<AtomicBool>> {
    install_cancel()
        .lock()
        .unwrap()
        .get(name)
        .map(|state| state.flag.clone())
}

pub(crate) fn install_cancel_token(name: &str) -> Result<tokio_util::sync::CancellationToken, String> {
    install_cancel()
        .lock()
        .map_err(|_| "安装任务状态锁已损坏".to_string())?
        .get(name)
        .map(|state| state.cancellation.clone())
        .ok_or_else(|| "安装任务已结束".to_string())
}

pub(crate) fn install_stop_reason(name: &str) -> Option<InstallStopReason> {
    let tasks = install_cancel().lock().unwrap_or_else(|error| error.into_inner());
    let state = tasks.get(name)?;
    state.reason.clone().or_else(|| {
        state
            .flag
            .load(Ordering::Relaxed)
            .then_some(InstallStopReason::UserCancelled)
    })
}

/// 嵌套任务收尾时恢复首个真实错误，停止信号不能替换成“用户取消”。
pub(crate) fn install_stop_error(name: &str, fallback: String) -> String {
    match install_stop_reason(name) {
        Some(InstallStopReason::Failed(error)) => error,
        Some(InstallStopReason::UserCancelled) => "用户取消安装".to_string(),
        None => fallback,
    }
}

/// 同一个安装任务共享连接池，避免整合包、基础库和资源各自叠加并发。
pub fn install_download_pool(name: &str, max_connections: usize) -> Arc<ConnectionPool> {
    let _ = name;
    crate::downloader::pool::process_connection_pool(max_connections)
}

/// 注册当前安装任务里的下载器，取消时直接中断下载器任务。
pub fn register_download_manager(
    name: &str,
    manager: &DownloadManager,
) -> DownloadManagerRegistration {
    let id = NEXT_DOWNLOAD_MANAGER_ID.fetch_add(1, Ordering::Relaxed);
    // 取消标志与下载器注册使用固定锁顺序，避免取消刚好发生在两次查询之间。
    let cancel_tasks = install_cancel().lock().unwrap();
    let already_cancelled = cancel_tasks
        .get(name)
        .is_some_and(|state| state.flag.load(Ordering::Relaxed));
    let mut managers = install_download_managers().lock().unwrap();
    managers
        .entry(name.to_string())
        .or_default()
        .push((id, manager.clone()));
    drop(managers);
    drop(cancel_tasks);
    if already_cancelled {
        manager.cancel_all();
    }
    DownloadManagerRegistration {
        name: name.to_string(),
        id,
    }
}

pub fn unregister_cancel(name: &str) {
    // 清理旧下载器期间保留任务锁，阻止同名任务注册。
    let mut tasks = install_cancel().lock().unwrap_or_else(|error| error.into_inner());
    let removed_task = tasks.remove(name);
    #[cfg(test)]
    install_task_test_checkpoint("before-manager-cleanup");
    let removed_managers = install_download_managers()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(name);
    drop(tasks);
    drop(removed_managers);
    drop(removed_task);
}

fn resolve_cancel_task_key(file_name: &str, game_dir: Option<&str>) -> Result<String, String> {
    if let Some(game_dir) = game_dir.filter(|value| !value.trim().is_empty()) {
        let task_key = scoped_task_key(game_dir, file_name);
        if install_cancel().lock().unwrap().contains_key(&task_key) {
            return Ok(task_key);
        }
        return Err(format!("未找到安装任务: {}", file_name));
    }

    {
        let tasks = install_cancel().lock().unwrap();
        if tasks.contains_key(file_name) {
            Ok(file_name.to_string())
        } else {
            let display_name = normalized_task_display_name(file_name);
            let mut matches = tasks
                .keys()
                .filter(|key| {
                    if let Some(exact) = key
                        .rsplit_once(SCOPED_TASK_SEPARATOR)
                        .and_then(|(_, name)| name.strip_prefix(CASE_SENSITIVE_TASK_PREFIX))
                    {
                        exact == file_name
                    } else {
                        scoped_task_display_name(key) == display_name
                    }
                })
                .cloned();
            let Some(first) = matches.next() else {
                return Err(format!("未找到安装任务: {}", file_name));
            };
            if matches.next().is_some() {
                return Err(format!(
                    "存在多个不同游戏目录的同名任务，必须指定游戏目录: {}",
                    file_name
                ));
            }
            Ok(first)
        }
    }
}

fn task_key_for_progress(
    file_name: &str,
    game_dir: Option<&str>,
    progress_id: &str,
) -> Result<Option<String>, String> {
    let game_dir = game_dir.filter(|dir| !dir.trim().is_empty());
    let folded = normalized_task_display_name(file_name);
    let mut candidates = {
        let tasks = install_cancel().lock().map_err(|_| "安装任务状态锁已损坏")?;
        let matching = tasks.iter().filter(|(key, state)| {
            state.progress_id.as_deref() == Some(progress_id)
                && ((game_dir.is_none() && key.as_str() == file_name)
                    || relative_task_scope(key)
                        .strip_prefix(CASE_SENSITIVE_TASK_PREFIX)
                        .map_or_else(|| scoped_task_display_name(key) == folded, |name| name == file_name))
        });
        let mut candidates = Vec::new();
        for (key, state) in matching {
            // 用登记时的请求路径和本次编号定位。共享盘断开后原请求仍能查询和取消。
            if game_dir.is_some() && state.requested_game_dir.as_deref() == game_dir {
                return Ok(Some(key.clone()));
            }
            candidates.push(key.clone());
        }
        candidates
    };
    if let Some(game_dir) = game_dir {
        if candidates.is_empty() {
            return Ok(None);
        }
        // 旧调用仍可以用目录别名；可能访问磁盘的分支由 IPC 的阻塞线程执行。
        let key = scoped_task_key(game_dir, file_name);
        return Ok(candidates.contains(&key).then_some(key));
    }
    if candidates.len() > 1 {
        return Err(format!("存在多个不同游戏目录的同名任务，必须指定游戏目录: {file_name}"));
    }
    Ok(candidates.pop())
}

/// 发布最终文件前与取消共用同一把锁，先到的一方决定任务状态。
pub(crate) fn begin_install_commit(task_key: &str) -> Result<(), String> {
    let mut tasks = install_cancel()
        .lock()
        .map_err(|_| "安装任务状态锁已损坏".to_string())?;
    let state = tasks
        .get_mut(task_key)
        .ok_or_else(|| "安装任务已结束".to_string())?;
    match &state.reason {
        Some(InstallStopReason::Failed(error)) => return Err(error.clone()),
        Some(InstallStopReason::UserCancelled) => return Err("用户取消安装".to_string()),
        None if state.flag.load(Ordering::Relaxed) => return Err("用户取消安装".to_string()),
        None => {}
    }
    state.committing = true;
    Ok(())
}

/// 用户取消与内部失败分别记录；先发生的终止原因不会被其他线程覆盖。
pub fn cancel_install_task(task_key: &str) -> Result<String, String> {
    stop_install_task(task_key, InstallStopReason::UserCancelled, None)?;
    Ok("cancelled".to_string())
}

pub(crate) fn abort_install_task(task_key: &str, error: &str) -> Result<(), String> {
    stop_install_task(task_key, InstallStopReason::Failed(error.to_string()), None)
}

fn stop_install_task(
    task_key: &str,
    reason: InstallStopReason,
    expected_progress: Option<Option<&str>>,
) -> Result<(), String> {
    let task_display_name = scoped_task_display_name(task_key);
    let managers = {
        let mut tasks = install_cancel().lock().unwrap_or_else(|error| error.into_inner());
        let state = tasks
            .get_mut(task_key)
            .ok_or_else(|| format!("未找到安装任务: {}", task_display_name))?;
        // 与取消标志在同一把锁下核对，防止旧请求命中已登记的同名新任务。
        if expected_progress.is_some_and(|expected| expected != state.progress_id.as_deref()) {
            return Err("该安装任务已结束或已被替换".to_string());
        }
        if state.committing {
            return Err("安装结果正在提交，请等待任务完成".to_string());
        }
        if state.reason.is_none() {
            state.reason = Some(if state.flag.load(Ordering::Relaxed) {
                InstallStopReason::UserCancelled
            } else {
                reason
            });
        }
        // 与下载器注册共用同一把锁，原因先于停止标志发布，且保持停止直到任务注销。
        state.flag.store(true, Ordering::Relaxed);
        state.cancellation.cancel();
        #[cfg(test)]
        install_task_test_checkpoint("before-manager-snapshot");
        // 快照与停止标志属于同一代任务；解锁后注销、重试也不会取消新下载器。
        install_download_managers()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(task_key)
            .cloned()
            .unwrap_or_default()
    };
    #[cfg(test)]
    install_task_test_checkpoint("before-manager-cancellation");
    for (_, manager) in managers {
        manager.cancel_all();
    }
    crate::downloader::pool::wake_process_connection_pool();

    eprintln!("[cancel] 已标记停止并中断下载器: {}", task_display_name);
    Ok(())
}

/// 取消安装命令；传入 gameDir 时精确取消对应游戏目录的任务。
#[tauri::command]
pub async fn cancel_modpack_install(
    file_name: String,
    game_dir: Option<String>,
    progress_id: Option<String>,
) -> Result<String, String> {
    tokio::task::spawn_blocking(move || cancel_modpack_install_blocking(file_name, game_dir, progress_id))
        .await
        .map_err(|error| format!("取消安装任务失败: {error}"))?
}

fn cancel_modpack_install_blocking(
    file_name: String,
    game_dir: Option<String>,
    progress_id: Option<String>,
) -> Result<String, String> {
    let task_key = if let Some(id) = progress_id.as_deref() {
        task_key_for_progress(&file_name, game_dir.as_deref(), id)?
            .ok_or_else(|| "该安装任务已结束或已被替换".to_string())?
    } else {
        resolve_cancel_task_key(&file_name, game_dir.as_deref())?
    };
    if scoped_task_display_name(&task_key)
        .split_once(':')
        .is_some_and(|(kind, _)| kind.eq_ignore_ascii_case("java-runtime"))
    {
        return Err("请使用对应的 Java 下载任务取消命令".to_string());
    }
    stop_install_task(
        &task_key,
        InstallStopReason::UserCancelled,
        Some(progress_id.as_deref()),
    )?;
    Ok("cancelled".to_string())
}

/// 取消标志仅表示已请求取消，任务注销后才能视为真正结束。
#[tauri::command]
pub async fn is_install_task_running(
    file_name: String,
    game_dir: String,
    progress_id: Option<String>,
) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || is_install_task_running_blocking(file_name, game_dir, progress_id))
        .await
        .map_err(|error| format!("查询安装任务状态失败: {error}"))?
}

fn is_install_task_running_blocking(
    file_name: String,
    game_dir: String,
    progress_id: Option<String>,
) -> Result<bool, String> {
    if file_name.trim().is_empty() || game_dir.trim().is_empty() {
        return Err("查询安装状态必须提供任务名称和游戏目录".to_string());
    }
    let task_key = if let Some(id) = progress_id.as_deref() {
        let Some(key) = task_key_for_progress(&file_name, Some(&game_dir), id)? else {
            return Ok(false);
        };
        key
    } else {
        scoped_task_key(&game_dir, &file_name)
    };
    let tasks = install_cancel()
        .lock()
        .map_err(|_| "安装任务状态锁已损坏".to_string())?;
    Ok(tasks.get(&task_key).is_some_and(|state| {
        progress_id
            .as_ref()
            .is_none_or(|id| state.progress_id.as_ref() == Some(id))
    }))
}

#[tauri::command]
pub async fn open_url(url: String) -> Result<(), String> {
    let parsed = url::Url::parse(url.trim()).map_err(|_| "链接格式无效".to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => return Err(format!("不支持的链接协议: {}", scheme)),
    }
    #[cfg(windows)]
    return tauri::async_runtime::spawn_blocking(move || {
        crate::auth::open_default_browser(&parsed, "外部链接")
    })
    .await
    .map_err(|error| format!("打开链接任务失败: {error}"))?;
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(parsed.as_str())
            .spawn()
            .map_err(|error| format!("打开链接失败: {error}"))?;
        Ok(())
    }
}

#[derive(Serialize, Clone, Default)]
pub struct InstanceInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none", rename = "instanceIdentity")]
    pub instance_identity: Option<String>,
    pub mc_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_major: Option<u32>,
    pub loader_type: String,
    pub loader_version: String,
    #[serde(skip_serializing_if = "Option::is_none", rename = "recommendedMemory")]
    pub recommended_memory: Option<u32>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename = "packRecommendedMemory"
    )]
    pub pack_recommended_memory: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "estimatedMemory")]
    pub estimated_memory: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "memorySource")]
    pub memory_source: Option<String>,
    #[serde(rename = "modCount")]
    pub mod_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_issue: Option<InstanceConfigIssue>,
}

#[derive(Serialize, Clone)]
pub struct InstanceConfigIssue {
    pub path: String,
    pub message: String,
}

pub(crate) fn version_java_major(json: &serde_json::Value) -> Option<u32> {
    json["javaVersion"]["majorVersion"]
        .as_u64()
        .and_then(|major| u32::try_from(major).ok())
        .filter(|major| *major > 0)
}

pub fn resolve_game_dir(game_dir: &str) -> PathBuf {
    let base = if !game_dir.is_empty() {
        PathBuf::from(game_dir)
    } else {
        let home = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
        Path::new(&home).join(".minecraft")
    };
    normalize_minecraft_dir(base)
}

pub fn validate_java_classpath_path(path: &Path, label: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Windows Java 按分号拆分类路径，因此检查绝对路径的全部组成部分。
        let absolute =
            std::path::absolute(path).map_err(|error| format!("解析{}失败: {}", label, error))?;
        if path.as_os_str().to_string_lossy().contains(';')
            || absolute.as_os_str().to_string_lossy().contains(';')
        {
            return Err(format!(
                "{}不能包含英文分号（;）：Windows Java 会将分号视为类路径分隔符，请使用不含分号的路径。当前路径: {}",
                label,
                absolute.display()
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = (path, label);
    Ok(())
}

pub fn normalize_minecraft_dir(path: PathBuf) -> PathBuf {
    let is_minecraft_dir = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            #[cfg(windows)]
            {
                name.eq_ignore_ascii_case(".minecraft")
            }
            #[cfg(not(windows))]
            {
                name == ".minecraft"
            }
        });
    if is_minecraft_dir {
        path
    } else {
        path.join(".minecraft")
    }
}

fn selected_game_directory(path: &Path) -> Result<String, String> {
    if !path.is_absolute() {
        return Err("请选择完整的游戏目录路径。".to_string());
    }
    let dir = normalize_minecraft_dir(path.to_path_buf());
    validate_java_classpath_path(&dir, "游戏目录")?;
    // 选择和实例读写都拒绝重解析点，不能保存后续无法使用的路径。
    ensure_no_redirect_components(&dir)?;
    let metadata = |path: &Path| std::fs::metadata(path)
        .map_err(|error| format!("无法读取游戏目录 {}: {error}", path.display()));
    // 最终的 .minecraft 可以尚未创建，父路径必须是可访问的目录。
    let usable = match std::fs::symlink_metadata(&dir) {
        Ok(_) => metadata(&dir)?.is_dir(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = dir.parent().ok_or("游戏目录没有有效的父目录")?;
            metadata(parent)?.is_dir()
        }
        Err(error) => return Err(format!("无法检查游戏目录 {}: {error}", dir.display())),
    };
    if !usable {
        return Err(format!("游戏目录路径已被文件占用，请选择其他目录：{}", dir.display()));
    }
    Ok(dir.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn validate_selected_game_directory(path: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || selected_game_directory(Path::new(&path)))
        .await
        .map_err(|error| format!("检查游戏目录失败: {error}"))?
}

pub fn versions_dir(game_dir: &Path) -> PathBuf {
    game_dir.join("versions")
}

pub fn libraries_dir(game_dir: &Path) -> PathBuf {
    game_dir.join("libraries")
}

pub fn assets_dir(game_dir: &Path) -> PathBuf {
    game_dir.join("assets")
}

pub(crate) fn resolved_assets_dir(game_dir: &Path) -> Result<PathBuf, String> {
    let assets = assets_dir(game_dir);
    // 共享目录只允许在 assets 根解析一次，子路径仍由调用方检查。
    match std::fs::symlink_metadata(&assets) {
        Ok(_) => {
            let resolved = assets
                .canonicalize()
                .map_err(|error| format!("解析资源目录失败: {error}"))?;
            if !resolved.is_dir() {
                return Err("资源目录不是文件夹".to_string());
            }
            Ok(resolved)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => game_dir
            .canonicalize()
            .map(|root| assets_dir(&root))
            .map_err(|error| format!("解析游戏目录失败: {error}")),
        Err(error) => Err(format!("检查资源目录失败: {error}")),
    }
}

pub fn version_dir(game_dir: &Path, name: &str) -> PathBuf {
    versions_dir(game_dir).join(name)
}

pub fn version_json_path(inst_dir: &Path, name: &str) -> PathBuf {
    inst_dir.join(format!("{name}.json"))
}

pub fn version_jar_path(inst_dir: &Path, name: &str) -> PathBuf {
    inst_dir.join(format!("{name}.jar"))
}

pub fn natives_dir(inst_dir: &Path, name: &str) -> PathBuf {
    inst_dir.join(format!("{name}-natives"))
}

pub(crate) const MAX_VERSION_JSON_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn read_bounded_game_json(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};

    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error::new(ErrorKind::InvalidData, "配置路径不是普通文件"));
    }
    let too_large = || Error::new(ErrorKind::InvalidData, "游戏 JSON 超出大小限制");
    if metadata.len() > max_bytes {
        return Err(too_large());
    }
    // 文件可能在读入时增长，仍须限制实际读取量。
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(too_large());
    }
    Ok(bytes)
}

pub struct MergedVersionJson {
    pub json: serde_json::Value,
    pub jar_version: String,
}

pub(crate) struct VersionConfigSnapshot {
    pub(crate) path: PathBuf,
    pub(crate) contents: Vec<u8>,
}

#[derive(Clone, Copy)]
enum VersionLibrarySelection<'a> {
    CurrentOs,
    CurrentOsAvailableParents,
    Launch(&'a str),
    PreserveRules,
}

impl VersionLibrarySelection<'_> {
    fn merge(
        self,
        mut parent: Vec<serde_json::Value>,
        mut child: Vec<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        let java_arch = match self {
            Self::CurrentOs | Self::CurrentOsAvailableParents => None,
            Self::Launch(arch) => Some(arch),
            Self::PreserveRules => {
                // 配置落盘后仍要按每次选择的 Java 解析，保留有条件覆盖的顺序。
                parent.append(&mut child);
                return parent;
            }
        };
        merge_version_libraries_for_os(parent, child, current_minecraft_os_name(), java_arch)
    }
}

pub fn load_merged_version_json(
    game_dir: &Path,
    version_name: &str,
) -> Result<MergedVersionJson, String> {
    load_merged_version_json_inner(
        game_dir,
        version_name,
        &mut Vec::new(),
        VersionLibrarySelection::CurrentOs,
        None,
    )
}

pub(crate) fn load_merged_version_json_for_launch(
    game_dir: &Path,
    version_name: &str,
    java_arch: &str,
) -> Result<MergedVersionJson, String> {
    load_merged_version_json_inner(
        game_dir,
        version_name,
        &mut Vec::new(),
        VersionLibrarySelection::Launch(java_arch),
        None,
    )
}

pub(crate) fn load_version_json_preserving_library_rules(
    game_dir: &Path,
    version_name: &str,
) -> Result<(MergedVersionJson, Vec<VersionConfigSnapshot>), String> {
    let mut sources = Vec::new();
    let merged = load_merged_version_json_inner(
        game_dir,
        version_name,
        &mut Vec::new(),
        VersionLibrarySelection::PreserveRules,
        Some(&mut sources),
    )?;
    Ok((merged, sources))
}

/// 导出和回档读取同一份运行时快照。外部导入的配置可引用暂时缺失的父版本。
pub(crate) fn load_mod_runtime_snapshot(
    game_dir: &Path,
    version_name: &str,
) -> Result<(MergedVersionJson, Vec<VersionConfigSnapshot>), String> {
    let mut sources = Vec::new();
    let merged = load_merged_version_json_inner(
        game_dir,
        version_name,
        &mut Vec::new(),
        VersionLibrarySelection::CurrentOsAvailableParents,
        Some(&mut sources),
    )?;
    Ok((merged, sources))
}

pub(crate) fn set_vanilla_library_maven_defaults(json: &mut serde_json::Value) {
    if let Some(libraries) = json
        .get_mut("libraries")
        .and_then(|value| value.as_array_mut())
    {
        for library in libraries
            .iter_mut()
            .filter_map(|value| value.as_object_mut())
        {
            if library
                .get("url")
                .and_then(|value| value.as_str())
                .is_none_or(|url| url.trim().is_empty())
            {
                // 原版库没有显式仓库时沿用 Mojang，避免合并后误用子版本的 Loader 仓库。
                library.insert("url".to_string(), "https://libraries.minecraft.net".into());
            }
        }
    }
}

fn load_merged_version_json_inner(
    game_dir: &Path,
    version_name: &str,
    loading: &mut Vec<String>,
    libraries: VersionLibrarySelection<'_>,
    mut sources: Option<&mut Vec<VersionConfigSnapshot>>,
) -> Result<MergedVersionJson, String> {
    let safe_name = safe_path_name(version_name, "版本名")?;
    if loading.len() >= 32 {
        return Err("版本继承层级超过限制".to_string());
    }
    if loading.iter().any(|name| name == &safe_name) {
        loading.push(safe_name);
        return Err(format!("版本继承存在循环: {}", loading.join(" -> ")));
    }

    let instance_dir = version_dir(game_dir, &safe_name);
    ensure_instance_published(&instance_dir)?;
    let json_path = version_json_path(&instance_dir, &safe_name);
    ensure_no_redirect_components(&json_path)?;
    let data = read_bounded_game_json(&json_path, MAX_VERSION_JSON_BYTES)
        .map_err(|e| format!("读取版本配置失败 {}: {}", json_path.display(), e))?;
    let mut child: serde_json::Value = serde_json::from_slice(&data)
        .map_err(|e| format!("解析版本配置失败 {}: {}", json_path.display(), e))?;
    if !child.is_object() {
        return Err(format!("版本配置必须是 JSON 对象: {}", json_path.display()));
    }
    if let Some(sources) = sources.as_deref_mut() {
        // 记录实际参与合并的每份原始配置，提交时按同一份快照复核。
        sources.push(VersionConfigSnapshot {
            path: json_path,
            contents: data,
        });
    }

    let explicit_jar = child
        .get("jar")
        .and_then(|value| value.as_str())
        .map(|value| safe_path_name(value, "版本 jar"))
        .transpose()?;
    let owns_client = child
        .get("downloads")
        .and_then(|value| value.get("client"))
        .is_some();
    let mut parent_name = child
        .get("inheritsFrom")
        .and_then(|value| value.as_str())
        .map(|value| safe_path_name(value, "父版本名"))
        .transpose()?;
    if matches!(libraries, VersionLibrarySelection::CurrentOsAvailableParents) {
        if let Some(parent) = &parent_name {
            let path = version_json_path(&version_dir(game_dir, parent), parent);
            ensure_no_redirect_components(&path)?;
            match std::fs::symlink_metadata(&path) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    parent_name = None;
                }
                Err(error) => return Err(format!("检查继承版本配置失败 {}: {error}", path.display())),
            }
        }
        if declared_mc_version(&child).is_none() {
            if let Some(jar) = explicit_jar.as_deref().filter(|jar| {
                let key = relative_instance_key(game_dir, jar);
                key != relative_instance_key(game_dir, &safe_name)
                    && parent_name.as_ref().is_none_or(|parent| key != relative_instance_key(game_dir, parent))
            }) {
                let path = version_json_path(&version_dir(game_dir, jar), jar);
                ensure_no_redirect_components(&path)?;
                match std::fs::symlink_metadata(&path) {
                    Ok(_) => {
                        // 单独指定的客户端可以不参与继承。读取它的版本依据，但不并入它的 Loader 或库。
                        loading.push(safe_name.clone());
                        let referenced = load_merged_version_json_inner(
                            game_dir, jar, loading, libraries, sources.as_deref_mut(),
                        );
                        loading.pop();
                        if let Some(version) = resolve_game_mc_version(&referenced?.json) {
                            child["clientVersion"] = serde_json::Value::String(version);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(format!("检查所引用的客户端配置失败 {}: {error}", path.display())),
                }
            }
        }
    }

    if matches!(libraries, VersionLibrarySelection::Launch(_) | VersionLibrarySelection::PreserveRules)
        && (parent_name.is_none() || owns_client)
        && detect_loader(&child, &safe_name).0 == "vanilla"
    {
        set_vanilla_library_maven_defaults(&mut child);
    }

    if let Some(parent_name) = parent_name {
        loading.push(safe_name.clone());
        let parent_result =
            load_merged_version_json_inner(game_dir, &parent_name, loading, libraries, sources);
        loading.pop();
        let parent = parent_result?;
        let needs_client_version = explicit_mc_version(&child).is_none();
        let inherited_client_version = needs_client_version.then(|| {
            // 自定义名称是目录标识。优先读取实际客户端版本或 Fabric 映射库。
            declared_mc_version(&child)
                .or_else(|| resolve_game_mc_version(&parent.json))
                .unwrap_or_else(|| parent.jar_version.clone())
        });
        let jar_version = explicit_jar.unwrap_or_else(|| {
            if owns_client {
                safe_name.clone()
            } else {
                parent.jar_version.clone()
            }
        });
        merge_version_json(&mut child, parent.json, libraries);
        if let Some(object) = child.as_object_mut() {
            object.remove("inheritsFrom");
            if let Some(inherited_client_version) = inherited_client_version {
                // 版本推断只写入内存中的合并结果。
                object.insert(
                    "clientVersion".to_string(),
                    serde_json::Value::String(inherited_client_version),
                );
            }
        }
        Ok(MergedVersionJson {
            json: child,
            jar_version,
        })
    } else {
        if let Some(entries) = child
            .get_mut("libraries")
            .and_then(|value| value.as_array_mut())
        {
            *entries = libraries.merge(Vec::new(), std::mem::take(entries));
        }
        Ok(MergedVersionJson {
            json: child,
            jar_version: explicit_jar.unwrap_or(safe_name),
        })
    }
}

pub(crate) fn version_main_class(json: &serde_json::Value) -> Result<&str, String> {
    json.get("mainClass")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|class| !class.is_empty())
        .ok_or_else(|| "合并后的版本配置缺少有效的 mainClass".to_string())
}

fn current_minecraft_os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "osx",
        os => os,
    }
}

fn current_minecraft_os_version() -> Option<&'static str> {
    static VERSION: OnceLock<Option<String>> = OnceLock::new();
    VERSION.get_or_init(platform_os_version).as_deref()
}

#[cfg(windows)]
fn platform_os_version() -> Option<String> {
    #[repr(C)]
    struct VersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(info: *mut VersionInfo) -> i32;
    }

    let mut info = VersionInfo {
        size: std::mem::size_of::<VersionInfo>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        service_pack: [0; 128],
    };
    // 版本规则使用 Java 的 os.version 格式。Windows 11 的内核版本仍是 10.0。
    (unsafe { RtlGetVersion(&mut info) } >= 0).then(|| format!("{}.{}", info.major, info.minor))
}

#[cfg(not(windows))]
fn platform_os_version() -> Option<String> {
    sysinfo::System::os_version()
}

pub(crate) fn version_rules_allowed(rules: Option<&serde_json::Value>, java_arch: &str) -> bool {
    library_rules_allowed_for_os(rules, current_minecraft_os_name(), Some(java_arch))
}

pub(crate) fn game_argument_rules_allowed(
    rules: Option<&serde_json::Value>,
    java_arch: &str,
) -> bool {
    metadata_rules_allowed_for_os(
        rules,
        current_minecraft_os_name(),
        current_minecraft_os_version(),
        Some(java_arch),
        |rule| {
            // 当前启动入口没有启用试用、快速加入等功能，各功能开关按 false 匹配。
            rule.get("features").is_none_or(|features| {
                features.as_object().is_some_and(|features| {
                    features
                        .values()
                        .all(|value| value.as_bool() == Some(false))
                })
            })
        },
    )
}

fn architecture_matches(rule_arch: &str, java_arch: &str) -> bool {
    match rule_arch.to_ascii_lowercase().as_str() {
        "x86" | "i386" | "i486" | "i586" | "i686" | "x86_32" => java_arch == "x86",
        "amd64" | "x86_64" | "x64" => java_arch == "x86_64",
        "arm64" | "aarch64" => matches!(java_arch, "arm64" | "aarch64"),
        other => other.eq_ignore_ascii_case(java_arch),
    }
}

pub(crate) fn library_rules_allowed_for_os(
    rules: Option<&serde_json::Value>,
    current_os: &str,
    java_arch: Option<&str>,
) -> bool {
    metadata_rules_allowed_for_os(
        rules,
        current_os,
        current_minecraft_os_version(),
        java_arch,
        |_| true,
    )
}

fn metadata_rules_allowed_for_os(
    rules: Option<&serde_json::Value>,
    current_os: &str,
    os_version: Option<&str>,
    java_arch: Option<&str>,
    feature_matches: impl Fn(&serde_json::Value) -> bool,
) -> bool {
    let Some(rules) = rules.and_then(|value| value.as_array()) else {
        return true;
    };
    let has_allow = rules
        .iter()
        .any(|rule| rule.get("action").and_then(|value| value.as_str()) == Some("allow"));
    let mut allowed = !has_allow;
    for rule in rules {
        if !feature_matches(rule) {
            continue;
        }
        let os = rule.get("os");
        let rule_os = os
            .and_then(|value| value.get("name"))
            .and_then(|value| value.as_str());
        if rule_os.is_some_and(|name| name != current_os) {
            continue;
        }
        if let Some(version) = os.and_then(|os| os.get("version")) {
            let matches = version.as_str().zip(os_version).is_some_and(|(pattern, version)| {
                pattern.len() <= 1024
                    && regex::RegexBuilder::new(pattern)
                        .size_limit(64 * 1024)
                        .build()
                        .is_ok_and(|pattern| pattern.is_match(version))
            });
            if !matches {
                continue;
            }
        }
        if let Some(arch) = java_arch {
            let rule_arch = os
                .and_then(|os| os.get("arch"))
                .and_then(|v| v.as_str());
            if rule_arch.is_some_and(|expected| !architecture_matches(expected, arch)) {
                continue;
            }
        }
        match rule.get("action").and_then(|value| value.as_str()) {
            Some("allow") => allowed = true,
            Some("disallow") => allowed = false,
            _ => {}
        }
    }
    allowed
}

#[cfg(not(windows))]
pub(crate) fn library_rules_allowed_for_current_os(rules: Option<&serde_json::Value>) -> bool {
    library_rules_allowed_for_os(rules, current_minecraft_os_name(), None)
}

fn merge_version_libraries_for_os(
    parent_libraries: Vec<serde_json::Value>,
    child_libraries: Vec<serde_json::Value>,
    current_os: &str,
    java_arch: Option<&str>,
) -> Vec<serde_json::Value> {
    let parent_libraries = parent_libraries.into_iter().filter(|library| {
        library_rules_allowed_for_os(library.get("rules"), current_os, java_arch)
    });
    let child_libraries = child_libraries.into_iter().filter(|library| {
        library_rules_allowed_for_os(library.get("rules"), current_os, java_arch)
    });
    let mut merged = Vec::new();
    let mut indexes = HashMap::new();
    for library in parent_libraries.chain(child_libraries) {
        let Some(key) = library
            .get("name")
            .and_then(|value| value.as_str())
            .and_then(crate::installer::library_merge_key)
        else {
            merged.push(library);
            continue;
        };
        if let Some(&index) = indexes.get(&key) {
            // 只有当前平台生效的子库才能覆盖父库，避免其他平台规则造成依赖缺失。
            merged[index] = library;
        } else {
            indexes.insert(key, merged.len());
            merged.push(library);
        }
    }
    merged
}

fn merge_version_json(
    child: &mut serde_json::Value,
    mut parent: serde_json::Value,
    selection: VersionLibrarySelection<'_>,
) {
    let (Some(child_object), Some(parent_object)) = (child.as_object_mut(), parent.as_object_mut())
    else {
        return;
    };

    if let Some(child_libraries) = child_object
        .get("libraries")
        .and_then(|value| value.as_array())
        .cloned()
    {
        let parent_libraries = parent_object
            .remove("libraries")
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        // 启动时先过滤实际 Java 架构，再去重，避免其它架构的子库覆盖可用父库。
        let libraries = selection.merge(parent_libraries, child_libraries);
        child_object.insert("libraries".to_string(), serde_json::Value::Array(libraries));
    }

    if let Some(child_arguments) = child_object.get("arguments").cloned() {
        if let Some(parent_arguments) = parent_object.remove("arguments") {
            child_object.insert(
                "arguments".to_string(),
                merge_version_arguments(parent_arguments, child_arguments),
            );
        }
    }

    for (key, value) in parent_object.iter() {
        child_object
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
}

fn merge_version_arguments(
    mut parent: serde_json::Value,
    child: serde_json::Value,
) -> serde_json::Value {
    let (Some(parent_object), Some(child_object)) = (parent.as_object_mut(), child.as_object())
    else {
        return child;
    };

    for (key, child_value) in child_object {
        if matches!(key.as_str(), "game" | "jvm") {
            let mut values = parent_object
                .remove(key)
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default();
            if let Some(child_values) = child_value.as_array() {
                values.extend(child_values.iter().cloned());
                parent_object.insert(key.clone(), serde_json::Value::Array(values));
                continue;
            }
        }
        parent_object.insert(key.clone(), child_value.clone());
    }
    parent
}

pub fn safe_path_name(value: &str, label: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err(format!("{}不能为空", label));
    }
    // 校验既有名称时保留原文；全角空白等字符属于文件名，裁剪会误指向另一个文件。
    if value.trim_end_matches(' ').ends_with('.') {
        return Err(format!("{}不能以句点结尾", label));
    }
    #[cfg(windows)]
    {
        // Win32 可能归一化末尾句点和首尾英文空格。
        if value.starts_with(' ') || value.ends_with(' ') {
            return Err(format!("{}首尾不能是英文空格", label));
        }
        // 冒号会创建 ADS（例如 foo.jar:bar），保留设备名也可能别名到系统设备。
        if value
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(format!("非法{}: {}", label, value));
        }
        let device = value
            .split_once('.')
            .map_or(value, |(prefix, _)| prefix)
            .to_ascii_uppercase();
        let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
            || ["COM", "LPT"].iter().any(|prefix| {
                device.strip_prefix(prefix).is_some_and(|suffix| {
                    matches!(
                        suffix,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
            });
        if reserved {
            return Err(format!("{}不能使用 Windows 保留设备名: {}", label, value));
        }
    }
    let mut components = std::path::Path::new(value).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(name)), None) if name == std::ffi::OsStr::new(value) => {
            Ok(value.to_string())
        }
        _ => Err(format!("非法{}: {}", label, value)),
    }
}

#[cfg(windows)]
fn is_windows_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn ensure_no_redirect_components(path: &std::path::Path) -> Result<(), String> {
    let mut current = path.to_path_buf();
    loop {
        match std::fs::symlink_metadata(&current) {
            Ok(metadata)
                if metadata.file_type().is_symlink() || is_windows_reparse_point(&metadata) =>
            {
                return Err(format!(
                    "路径包含符号链接或 Windows 重解析点: {}",
                    current.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("检查路径失败 {}: {}", current.display(), error));
            }
        }
        if !current.pop() {
            break;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn validate_windows_join_component(part: &std::ffi::OsStr) -> Result<(), String> {
    safe_path_name(&part.to_string_lossy(), "归档路径段").map(|_| ())
}

pub fn safe_join(base: &std::path::Path, relative: &str) -> Result<std::path::PathBuf, String> {
    let mut out = std::path::PathBuf::new();
    for component in std::path::Path::new(relative).components() {
        match component {
            std::path::Component::Normal(part) => {
                #[cfg(windows)]
                validate_windows_join_component(part)?;
                out.push(part);
            }
            std::path::Component::CurDir => {}
            _ => return Err(format!("非法相对路径: {}", relative)),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("相对路径不能为空".to_string());
    }
    let joined = base.join(out);
    ensure_no_redirect_components(&joined)?;
    Ok(joined)
}

pub fn set_minecraft_language(instance_dir: &std::path::Path, lang: &str) -> Result<(), String> {
    ensure_no_redirect_components(instance_dir)?;
    let safe_lang = safe_path_name(lang, "语言代码")?;
    let options_path = instance_dir.join("options.txt");
    ensure_no_redirect_components(&options_path)?;
    let mut lines = if options_path.exists() {
        std::fs::read_to_string(&options_path)
            .map_err(|e| format!("读取语言配置失败: {}", e))?
            .lines()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let mut found = false;
    for line in &mut lines {
        if line.trim_start().starts_with("lang:") {
            *line = format!("lang:{}", safe_lang);
            found = true;
            break;
        }
    }
    if !found {
        lines.push(format!("lang:{}", safe_lang));
    }

    std::fs::write(&options_path, format!("{}\n", lines.join("\n")))
        .map_err(|e| format!("写入语言配置失败: {}", e))
}

#[cfg(test)]
thread_local! {
    // 每个测试线程独立暂停在任务交接边界，不影响其他并发测试的全局注册表。
    static INSTALL_TASK_TEST_CHECKPOINT: std::cell::RefCell<Option<Box<dyn FnMut(&'static str)>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn install_task_test_checkpoint(stage: &'static str) {
    INSTALL_TASK_TEST_CHECKPOINT.with(|checkpoint| {
        if let Some(callback) = checkpoint.borrow_mut().as_mut() {
            callback(stage);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        begin_install_commit, cancel_install_task,
        cancel_modpack_install_blocking as cancel_modpack_install, detect_loader,
        list_installed_versions_blocking, load_merged_version_json, merge_version_libraries_for_os,
        normalize_minecraft_dir, safe_join, safe_path_name, scoped_task_key,
        set_minecraft_language, strip_launcher_private_version_fields, try_register_cancel,
        try_register_delete_task, unregister_cancel,
    };

    #[test]
    fn 更新等文件任务收尾期间拒绝新任务并在失败后释放状态() {
        let gate = super::FileTaskGate::default();
        let active = gate.begin().unwrap();
        let error = gate
            .wait_for_handoff(std::time::Duration::ZERO, || {
                assert!(gate.begin().is_err());
            })
            .err()
            .unwrap();
        assert!(error.contains("仍有文件操作"));
        drop(active);

        let second = gate.begin().unwrap();
        let handoff = gate
            .wait_for_handoff(std::time::Duration::from_secs(1), || {
                assert!(gate.begin().is_err());
                drop(second);
            })
            .unwrap();
        assert!(gate.begin().is_err());
        drop(handoff);
        assert!(gate.begin().is_ok());
    }

    #[test]
    fn 取消和提交只有先到者能决定安装结果() {
        let cancelled = format!("cancel-before-commit-{:016x}", rand::random::<u64>());
        let committing = format!("commit-before-cancel-{:016x}", rand::random::<u64>());

        let cancelled_flag = try_register_cancel(&cancelled).unwrap();
        cancel_install_task(&cancelled).unwrap();
        assert!(begin_install_commit(&cancelled)
            .unwrap_err()
            .contains("用户取消"));
        assert!(cancelled_flag.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&cancelled);

        let committing_flag = try_register_cancel(&committing).unwrap();
        begin_install_commit(&committing).unwrap();
        assert!(cancel_install_task(&committing)
            .unwrap_err()
            .contains("正在提交"));
        assert!(!committing_flag.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&committing);
    }

    #[test]
    fn 通用取消命令不能取消内部_java_任务() {
        let display_name = format!("java-runtime:21:{:016x}", rand::random::<u64>());
        let game_dir = std::env::temp_dir().to_string_lossy().into_owned();
        let task_key = scoped_task_key(&game_dir, &display_name);
        let flag = try_register_cancel(&task_key).unwrap();
        assert!(cancel_modpack_install(display_name, Some(game_dir), None).is_err());
        assert!(cancel_modpack_install(task_key.clone(), None, None).is_err());
        assert!(!flag.load(std::sync::atomic::Ordering::Relaxed));
        cancel_install_task(&task_key).unwrap();
        unregister_cancel(&task_key);
    }

    #[test]
    fn 迟到取消和状态查询只匹配原任务编号() {
        let fixture = DeletionTestDir::new();
        let game_dir = fixture.game_dir();
        let name = "同名安装".to_string();
        let key = scoped_task_key(&game_dir, &name);
        super::try_register_cancel_for_progress(&key, Some("old"), Some(&game_dir)).unwrap();
        unregister_cancel(&key);
        let flag = super::try_register_cancel_for_progress(&key, Some("new"), Some(&game_dir)).unwrap();
        let cancellation = super::install_cancel_token(&key).unwrap();
        assert!(
            cancel_modpack_install(name.clone(), Some(game_dir.clone()), Some("old".into()))
                .is_err()
        );
        assert!(cancel_modpack_install(name.clone(), Some(game_dir.clone()), None).is_err());
        assert!(!super::is_install_task_running_blocking(
            name.clone(),
            game_dir.clone(),
            Some("old".into())
        )
        .unwrap());
        let other_dir = fixture.game_dir() + "-other";
        assert!(!super::is_install_task_running_blocking(
            name.clone(), other_dir.clone(), Some("new".into()),
        ).unwrap());
        assert!(cancel_modpack_install(name.clone(), Some(other_dir), Some("new".into())).is_err());
        assert!(
            super::is_install_task_running_blocking(name.clone(), game_dir.clone(), Some("new".into()))
                .unwrap()
        );
        assert!(!flag.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!cancellation.is_cancelled());
        cancel_modpack_install(name, Some(game_dir), Some("new".into())).unwrap();
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
        assert!(cancellation.is_cancelled());
        unregister_cancel(&key);
    }

    #[cfg(windows)]
    #[test]
    fn windows路径身份只折叠不敏感的父级并保留常规键() {
        use std::path::Path;
        let upper = Path::new(r"\\?\E:\游戏\A\.minecraft");
        let lower = Path::new(r"\\?\E:\游戏\a\.minecraft");
        let sensitive = |parent: &Path| Some(parent == Path::new(r"\\?\E:\游戏"));
        assert_eq!(
            super::windows_task_path_key(upper, sensitive),
            "case-sensitive:E:/游戏/A/.MINECRAFT"
        );
        assert_ne!(
            super::windows_task_path_key(upper, sensitive),
            super::windows_task_path_key(lower, sensitive)
        );
        assert_eq!(
            super::windows_task_path_key(lower, |_| Some(false)),
            "E:/游戏/A/.MINECRAFT"
        );
        assert_eq!(
            super::windows_task_path_key(Path::new(r"\\?\UNC\sharehost\game\Folder"), |_| Some(
                false
            )),
            "//SHAREHOST/GAME/FOLDER"
        );
    }

    #[test]
    fn java元数据只接受有效主版本() {
        for major in [7u64, 8, 16, 21, 25] {
            assert_eq!(
                super::version_java_major(
                    &serde_json::json!({"javaVersion":{"majorVersion":major}})
                ),
                Some(major as u32)
            );
        }
        for value in [
            serde_json::Value::Null,
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(21.5),
            serde_json::json!("21"),
            serde_json::json!(u64::MAX),
        ] {
            assert_eq!(
                super::version_java_major(
                    &serde_json::json!({"javaVersion":{"majorVersion":value}})
                ),
                None
            );
        }
    }

    #[test]
    fn legacy_neoforge_保存后保留加载器类型及完整版本() {
        let mut json = serde_json::json!({
            "id": "自定义实例",
            "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
            "loader": {"type": "neoforge", "version": "1.20.1-47.1.106"},
            "arguments": {"game": ["--launchTarget", "forgeclient", "--fml.forgeVersion", "47.1.106", "--fml.mcVersion", "1.20.1"]},
            "libraries": [
                {"name": "net.minecraftforge:fmlloader:1.20.1-47.1.106"},
                {"name": "net.neoforged:forge:1.20.1-47.1.106:client"}
            ]
        });
        let expected = ("neoforge".to_string(), "1.20.1-47.1.106".to_string());
        assert_eq!(detect_loader(&json, "自定义实例"), expected);
        strip_launcher_private_version_fields(&mut json);
        assert!(json.get("loader").is_none());
        let saved = serde_json::to_string(&json).unwrap();
        let reloaded = serde_json::from_str(&saved).unwrap();
        assert_eq!(detect_loader(&reloaded, "自定义实例"), expected);
    }

    #[test]
    fn neoforge_特征优先于兼容的_forge_参数() {
        let json = serde_json::json!({
            "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
            "arguments": {"game": ["--fml.forgeVersion", "47.1.106"]},
            "libraries": [{"name": "net.neoforged.fancymodloader:loader:47.1.106"}]
        });
        assert_eq!(
            detect_loader(&json, "test"),
            ("neoforge".to_string(), "47.1.106".to_string())
        );
    }

    #[test]
    fn 现代_neoforge_与真正_forge_和其他加载器保持识别() {
        for (json, kind, version) in [
            (
                serde_json::json!({"arguments": {"game": ["--fml.forgeVersion", "47.1.0", "--fml.neoForgeVersion", "21.1.1"]}}),
                "neoforge",
                "21.1.1",
            ),
            (
                serde_json::json!({"libraries": [{"name": "net.neoforged:neoforge:21.1.1:client"}]}),
                "neoforge",
                "21.1.1",
            ),
            (
                serde_json::json!({"arguments": {"game": ["--fml.forgeVersion", "47.1.106"]}, "libraries": [{"name": "net.minecraftforge:forge:1.20.1-47.1.106"}]}),
                "forge",
                "47.1.106",
            ),
            (
                serde_json::json!({"arguments": {"game": ["--fml.forgeVersion", "47.1.106"]}, "libraries": [{"name": "net.neoforged:JarJarSelector:0.4.0"}, {"name": "net.minecraftforge:forge:1.20.1-47.1.106"}]}),
                "forge",
                "47.1.106",
            ),
            (
                serde_json::json!({"libraries": [{"name": "net.minecraftforge:fmlloader:1.20.1-47.1.106"}]}),
                "forge",
                "47.1.106",
            ),
            (
                serde_json::json!({"libraries": [{"name": "net.fabricmc:fabric-loader:0.16.0"}]}),
                "fabric",
                "0.16.0",
            ),
            (
                serde_json::json!({"libraries": [{"name": "org.quiltmc:quilt-loader:0.26.0"}]}),
                "quilt",
                "0.26.0",
            ),
            (
                serde_json::json!({"mainClass": "net.minecraft.client.main.Main"}),
                "vanilla",
                "",
            ),
        ] {
            assert_eq!(
                detect_loader(&json, "test"),
                (kind.to_string(), version.to_string())
            );
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("oaoi_test_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 版本规则同时检查_windows_版本和_java_架构() {
        let rules = serde_json::json!([
            {"action": "allow", "os": {"name": "windows", "version": r"^10\.0$", "arch": "x86_64"}},
            {"action": "disallow", "os": {"name": "windows", "version": r"^6\."}}
        ]);
        let allowed = |version, arch| {
            super::metadata_rules_allowed_for_os(Some(&rules), "windows", version, Some(arch), |_| true)
        };
        assert!(allowed(Some("10.0"), "x86_64"));
        assert!(!allowed(Some("6.3"), "x86_64"));
        assert!(!allowed(Some("10.0"), "x86"));
        assert!(!allowed(None, "x86_64"));

        #[cfg(windows)]
        {
            let current = super::current_minecraft_os_version().unwrap();
            let rules = serde_json::json!([{
                "action": "allow",
                "os": {"name": "windows", "version": format!("^{}$", regex::escape(current))}
            }]);
            assert!(super::version_rules_allowed(Some(&rules), "x86_64"));
        }
    }

    #[test]
    fn 游戏_json_允许上限长度并拒绝更大的配置() {
        let dir = temp_dir("bounded-game-json");
        let path = dir.join("配置.json");
        std::fs::write(&path, b"{}").unwrap();
        assert_eq!(super::read_bounded_game_json(&path, 2).unwrap(), b"{}");
        let error = super::read_bounded_game_json(&path, 1).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            super::read_bounded_game_json(&dir.join("缺失.json"), 2).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 安装终止原因保留先发生的事件且重试不继承旧状态() {
        for user_first in [false, true] {
            let name = format!("install-stop-order-{:032x}", rand::random::<u128>());
            let flag = try_register_cancel(&name).unwrap();
            if user_first {
                super::cancel_install_task(&name).unwrap();
                super::abort_install_task(&name, "assets HTTP 503").unwrap();
            } else {
                super::abort_install_task(&name, "assets HTTP 503").unwrap();
                super::cancel_install_task(&name).unwrap();
            }
            super::abort_install_task(&name, "后续兄弟任务停止").unwrap();
            let expected = if user_first {
                super::InstallStopReason::UserCancelled
            } else {
                super::InstallStopReason::Failed("assets HTTP 503".to_string())
            };
            assert_eq!(super::install_stop_reason(&name), Some(expected));
            assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
            unregister_cancel(&name);
            let retry = try_register_cancel(&name).unwrap();
            assert!(!retry.load(std::sync::atomic::Ordering::Relaxed));
            assert_eq!(super::install_stop_reason(&name), None);
            assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
            unregister_cancel(&name);
        }
    }

    fn check_install_task_generation_handoff(cancel_old: bool) {
        use crate::downloader::{
            DownloadCandidate, DownloadEngineOptions, DownloadManager, DownloadRequest,
        };
        use std::sync::{mpsc, TryLockError};
        use std::time::Duration;

        let timeout = Duration::from_secs(10);
        let name = format!("install-generation-{:032x}", rand::random::<u128>());
        let old_flag = try_register_cancel(&name).unwrap();
        let old_manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let old_registration = super::register_download_manager(&name, &old_manager);
        let new_manager = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let boundary = if cancel_old {
            "before-manager-snapshot"
        } else {
            "before-manager-cleanup"
        };
        let (checkpoint_tx, checkpoint_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let old_name = name.clone();
        let old_task = std::thread::spawn(move || {
            super::INSTALL_TASK_TEST_CHECKPOINT.with(|checkpoint| {
                *checkpoint.borrow_mut() = Some(Box::new(move |stage| {
                    if stage == boundary || stage == "before-manager-cancellation" {
                        checkpoint_tx.send(stage).unwrap();
                        resume_rx.recv_timeout(timeout).unwrap();
                    }
                }));
            });
            if cancel_old {
                super::cancel_install_task(&old_name).unwrap();
            } else {
                unregister_cancel(&old_name);
            }
        });
        assert_eq!(checkpoint_rx.recv_timeout(timeout).unwrap(), boundary);
        let task_lock_held = matches!(
            super::install_cancel().try_lock(),
            Err(TryLockError::WouldBlock)
        );

        let retry_name = name.clone();
        let retry_manager = new_manager.clone();
        let (retry_tx, retry_rx) = mpsc::channel();
        let retry = std::thread::spawn(move || {
            if cancel_old {
                unregister_cancel(&retry_name);
            }
            let flag = try_register_cancel(&retry_name).unwrap();
            let registration = super::register_download_manager(&retry_name, &retry_manager);
            retry_tx.send(()).unwrap();
            (flag, registration)
        });
        // 暂停旧任务清理，让同名重试先登记。
        if !task_lock_held {
            retry_rx.recv_timeout(timeout).unwrap();
        }
        resume_tx.send(()).unwrap();
        if cancel_old {
            assert_eq!(
                checkpoint_rx.recv_timeout(timeout).unwrap(),
                "before-manager-cancellation"
            );
        }
        if task_lock_held {
            retry_rx.recv_timeout(timeout).unwrap();
        }
        if cancel_old {
            // 此时旧快照已经取得、新任务已经注册，旧 cancel_all 必须仍只作用于旧下载器。
            resume_tx.send(()).unwrap();
        }
        old_task.join().unwrap();
        let (new_flag, new_registration) = retry.join().unwrap();
        drop(old_registration);

        let fixture = DeletionTestDir::new();
        let dest = fixture.0.join("cached-download.bin");
        std::fs::write(&dest, b"cached").unwrap();
        let request = || {
            DownloadRequest::new(
                "generation-probe",
                vec![DownloadCandidate::new("https://example.invalid/cached")],
                &dest,
            )
            .with_expected_size(6)
        };
        let old_result = old_manager.download_one(request(), |_| {});
        let new_result = new_manager.download_one(request(), |_| {});
        let new_was_cancelled = new_flag.load(std::sync::atomic::Ordering::Relaxed);
        super::cancel_install_task(&name).unwrap();
        let new_cancel_result = new_manager.download_one(request(), |_| {});
        let new_cancel_flag = new_flag.load(std::sync::atomic::Ordering::Relaxed);
        drop(new_registration);
        unregister_cancel(&name);

        assert_eq!(
            old_flag.load(std::sync::atomic::Ordering::Relaxed),
            cancel_old
        );
        assert_eq!(old_result.is_err(), cancel_old);
        assert!(new_result.is_ok(), "旧任务影响了新下载器: {new_result:?}");
        assert!(!new_was_cancelled);
        assert!(new_cancel_flag);
        assert!(
            new_cancel_result.unwrap_err().contains("cancel"),
            "旧注销不能移除新任务的下载器注册"
        );
    }

    #[test]
    fn 同名任务交接_旧注销不能清理重试下载器() {
        check_install_task_generation_handoff(false);
    }

    #[test]
    fn 同名任务交接_旧取消快照不能中断重试下载器() {
        check_install_task_generation_handoff(true);
    }

    #[test]
    fn 查询任务状态按游戏目录隔离且取消后仍等待注销() {
        let root = temp_dir("install-running-state");
        let game_dir = root.join("游戏目录").to_string_lossy().to_string();
        let other_dir = root.join("另一个目录").to_string_lossy().to_string();
        let name = "状态查询整合包.zip".to_string();
        let task_key = scoped_task_key(&game_dir, &name);
        assert!(!super::is_install_task_running_blocking(name.clone(), game_dir.clone(), None).unwrap());
        let flag = try_register_cancel(&task_key).unwrap();
        assert!(super::is_install_task_running_blocking(name.clone(), game_dir.clone(), None).unwrap());
        assert!(!super::is_install_task_running_blocking(name.clone(), other_dir, None).unwrap());
        cancel_modpack_install(name.clone(), Some(game_dir.clone()), None).unwrap();
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
        assert!(super::is_install_task_running_blocking(name.clone(), game_dir.clone(), None).unwrap());
        unregister_cancel(&task_key);
        assert!(!super::is_install_task_running_blocking(name.clone(), game_dir, None).unwrap());
        assert!(super::is_install_task_running_blocking(name, String::new(), None).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 资源管理器路径保留共享地址和中文目录() {
        for (input, expected) in [
            (
                r"\\?\UNC\服务器\共享目录\我的 世界",
                r"\\服务器\共享目录\我的 世界",
            ),
            (r"\\?\E:\游戏目录\我的 世界", r"E:\游戏目录\我的 世界"),
            (r"\\服务器\共享目录", r"\\服务器\共享目录"),
            (r"E:\游戏目录", r"E:\游戏目录"),
        ] {
            assert_eq!(super::explorer_path(std::path::Path::new(input)), expected);
        }
    }

    #[test]
    fn 首次创建游戏目录后仍能取消原任务并阻止重复注册() {
        let root = temp_dir("new-directory-task-key");
        let game = root.join("新的游戏目录").join("子目录");
        let game_dir = game.to_string_lossy().to_string();
        let display_name = "首次安装取消";
        let before = scoped_task_key(&game_dir, display_name);
        let flag = try_register_cancel(&before).unwrap();
        std::fs::create_dir_all(game.join(".minecraft")).unwrap();
        let after = scoped_task_key(&game_dir, display_name);
        assert_eq!(before, after);
        assert!(try_register_cancel(&after).is_err());
        cancel_modpack_install(display_name.to_string(), Some(game_dir), None).unwrap();
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&before);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 任务键区分不同游戏目录并统一_minecraft_目录写法() {
        let first_root = temp_dir("task-key-a");
        let second_root = temp_dir("task-key-b");
        let first = scoped_task_key(first_root.to_string_lossy().as_ref(), "同名任务");
        let first_explicit = scoped_task_key(
            first_root.join(".minecraft").to_string_lossy().as_ref(),
            "同名任务",
        );
        let first_with_parent = scoped_task_key(
            first_root
                .join("temp")
                .join("..")
                .join(".minecraft")
                .to_string_lossy()
                .as_ref(),
            "同名任务",
        );
        let second = scoped_task_key(second_root.to_string_lossy().as_ref(), "同名任务");

        assert_eq!(first, first_explicit);
        assert_eq!(first, first_with_parent);
        assert_ne!(first, second);
        let _ = std::fs::remove_dir_all(first_root);
        let _ = std::fs::remove_dir_all(second_root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_接受不同大小写的_minecraft_目录名() {
        let path = std::path::PathBuf::from(r"E:\Games\.Minecraft");
        assert_eq!(normalize_minecraft_dir(path.clone()), path);
    }

    #[cfg(windows)]
    #[test]
    fn 同一实例的大小写别名不能重复安装且可以取消() {
        let root = temp_dir("case-alias-task");
        let game_dir = root.to_string_lossy();
        let name = format!("CaseAlias-{:016x}", rand::random::<u64>());
        let first = scoped_task_key(&game_dir, &name);
        let alias = scoped_task_key(&game_dir, &name.to_ascii_lowercase());
        assert_eq!(first, alias);
        let flag = try_register_cancel(&first).unwrap();
        assert!(try_register_cancel(&alias).is_err());
        cancel_modpack_install(name.to_ascii_uppercase(), None, None).unwrap();
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&first);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_任务身份遵循真实文件名且创建前后稳定() {
        let fixture = DeletionTestDir::new();
        for (index, (first_name, second_name)) in [
            ("K", "K"),
            ("Test", "test"),
            ("Σ", "σ"),
            ("σ", "ς"),
            ("I", "ı"),
            ("ß", "SS"),
            ("Ǆ", "ǆ"),
            ("Ǆ", "ǅ"),
            ("𐐀", "𐐨"),
        ]
        .into_iter()
        .enumerate()
        {
            let root = fixture.0.join(format!("pair-{index}"));
            let game_dir = root.to_string_lossy();
            let first_key = scoped_task_key(&game_dir, first_name);
            let second_key = scoped_task_key(&game_dir, second_name);
            let versions = root.join(".minecraft").join("versions");
            let first_dir = versions.join(first_name);
            let second_dir = versions.join(second_name);
            std::fs::create_dir_all(&first_dir).unwrap();
            std::fs::create_dir_all(&second_dir).unwrap();
            // 使用真实目录解析判断别名，避免把 Unicode 语言学规则当作文件系统规则。
            let same_directory =
                first_dir.canonicalize().unwrap() == second_dir.canonicalize().unwrap();
            assert_eq!(first_key, scoped_task_key(&game_dir, first_name));
            assert_eq!(second_key, scoped_task_key(&game_dir, second_name));
            assert_eq!(
                first_key == second_key,
                same_directory,
                "{first_name}/{second_name}"
            );
            if first_name == "K" {
                assert!(!same_directory);
            }

            let first = try_register_cancel(&first_key).unwrap();
            let second = if same_directory {
                assert!(try_register_cancel(&second_key).is_err());
                None
            } else {
                Some(try_register_cancel(&second_key).unwrap())
            };
            assert!(super::is_install_task_running_blocking(
                second_name.to_string(),
                game_dir.to_string(),
                None
            )
            .unwrap());
            let cancel_name = if same_directory {
                second_name
            } else {
                first_name
            };
            cancel_modpack_install(cancel_name.to_string(), Some(game_dir.to_string()), None)
                .unwrap();
            assert!(first.load(std::sync::atomic::Ordering::Relaxed));
            if let Some(second) = second {
                assert!(!second.load(std::sync::atomic::Ordering::Relaxed));
                unregister_cancel(&second_key);
            }
            unregister_cancel(&first_key);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_区分大小写的版本目录隔离任务和持久缓存() {
        use std::os::windows::process::CommandExt;

        let fixture = DeletionTestDir::new();
        let game_dir = fixture.game_dir();
        let root = super::resolve_game_dir(&game_dir);
        let versions = super::versions_dir(&root);
        let path = super::explorer_path(&versions);
        let command = std::process::Command::new("fsutil.exe")
            .args(["file", "setCaseSensitiveInfo", &path, "enable"])
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        if !command.status.success() {
            eprintln!("当前 Windows 未允许在测试目录设置大小写标志，跳过真实目录验证");
            return;
        }
        assert!(super::versions_names_are_case_sensitive(&root));

        let name = format!("CaseTest-{:016x}", rand::random::<u64>());
        let lower_name = name.to_ascii_lowercase();
        let upper = fixture.version_dir(&name);
        let lower = fixture.version_dir(&lower_name);
        std::fs::create_dir(&upper).unwrap();
        std::fs::create_dir(&lower).unwrap();
        let first = scoped_task_key(&game_dir, &name);
        let second = scoped_task_key(&game_dir, &lower_name);
        assert_ne!(first, second);
        assert_ne!(
            super::instance_storage_key(&root, &name),
            super::instance_storage_key(&root, &lower_name)
        );
        assert!(super::legacy_instance_storage_key(&root, &name).is_none());
        assert!(super::legacy_instance_storage_key(&root, &lower_name).is_none());

        let flag_first = try_register_cancel(&first).unwrap();
        let flag_second = try_register_cancel(&second).unwrap();
        cancel_modpack_install(lower_name.clone(), Some(game_dir.clone()), None).unwrap();
        assert!(!flag_first.load(std::sync::atomic::Ordering::Relaxed));
        assert!(flag_second.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&first);
        unregister_cancel(&second);

        std::fs::remove_dir(upper).unwrap();
        let cache = root.join("launcher-data").join("mod-update-cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join(format!("{name}.json")), r#"{"fixture":"upper"}"#).unwrap();
        assert!(
            crate::mod_update::read_mod_update_cache_data(&root, &lower_name)
                .unwrap()
                .is_none()
        );
        std::fs::remove_file(cache.join(format!("{name}.json"))).unwrap();
        std::fs::write(
            cache.join(format!("{lower_name}.json")),
            r#"{"fixture":"lower"}"#,
        )
        .unwrap();
        assert_eq!(
            crate::mod_update::read_mod_update_cache_data(&root, &lower_name)
                .unwrap()
                .as_deref(),
            Some(r#"{"fixture":"lower"}"#)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_独立游戏目录不共用任务或删除占位() {
        let fixture = DeletionTestDir::new();
        let first_root = fixture.0.join("K");
        let second_root = fixture.0.join("K");
        let first_game = first_root.to_string_lossy();
        let second_game = second_root.to_string_lossy();
        let first_key = scoped_task_key(&first_game, "相同任务");
        let second_key = scoped_task_key(&second_game, "相同任务");
        assert_ne!(first_key, second_key);
        assert_ne!(
            super::game_directory_identity(&first_game).unwrap(),
            super::game_directory_identity(&second_game).unwrap()
        );
        for root in [&first_root, &second_root] {
            std::fs::create_dir_all(root.join(".minecraft")).unwrap();
        }
        assert_ne!(
            first_root.canonicalize().unwrap(),
            second_root.canonicalize().unwrap()
        );
        assert_eq!(first_key, scoped_task_key(&first_game, "相同任务"));
        assert_eq!(second_key, scoped_task_key(&second_game, "相同任务"));
        let first = try_register_cancel(&first_key).unwrap();
        let second = try_register_cancel(&second_key).unwrap();
        let alias = fixture.0.join("k").to_string_lossy().to_string();
        assert_eq!(
            super::game_directory_identity(&first_game).unwrap(),
            super::game_directory_identity(&alias).unwrap()
        );
        cancel_modpack_install("相同任务".to_string(), Some(alias), None).unwrap();
        assert!(first.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!second.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&first_key);
        unregister_cancel(&second_key);

        let deleting = try_register_delete_task(&first_game, "待删除").unwrap();
        assert!(try_register_cancel(&first_key).is_err());
        assert!(try_register_cancel(&second_key).is_ok());
        unregister_cancel(&second_key);
        unregister_cancel(&deleting);
        assert!(try_register_cancel(&first_key).is_ok());
        unregister_cancel(&first_key);
    }

    #[test]
    fn 名称拒绝尾点别名并保留正常中文名称() {
        assert!(safe_path_name("Test.", "版本名").is_err());
        assert!(safe_path_name("Test. ", "版本名").is_err());
        assert_eq!(
            safe_path_name("我的版本 1.2", "版本名").unwrap(),
            "我的版本 1.2"
        );
    }

    #[test]
    fn 名称校验保留全角空白且拒绝路径分隔符归一化() {
        for name in ["\u{3000}实例", "实例\u{3000}", "\u{3000}", "\u{3000}a.jar"] {
            assert_eq!(safe_path_name(name, "名称").unwrap(), name);
        }
        for name in ["", ".", "..", "a/", "./a", "a/b"] {
            assert!(safe_path_name(name, "名称").is_err(), "应拒绝 {name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows名称拒绝保留设备名和备用数据流() {
        for name in ["CON", "con.txt", "NUL", "COM1", "LPT9", "日志.txt:备用"] {
            assert!(safe_path_name(name, "文件名").is_err(), "应拒绝 {name}");
        }
        assert!(safe_path_name("目录 ", "文件名").is_err());
        assert!(safe_path_name(" 目录", "文件名").is_err());
    }

    #[test]
    fn 选择目录时核对最终游戏目录类型并允许尚未创建() {
        let root = temp_dir("selected-game-dir");
        let game = root.join(".minecraft");
        assert_eq!(super::selected_game_directory(&root).unwrap(), game.to_string_lossy());
        assert!(!game.exists());
        std::fs::write(&game, b"existing").unwrap();
        assert!(super::selected_game_directory(&root).unwrap_err().contains("被文件占用"));
        assert!(super::selected_game_directory(&game).is_err());
        std::fs::remove_file(&game).unwrap();
        std::fs::create_dir(&game).unwrap();
        assert_eq!(super::selected_game_directory(&game).unwrap(), game.to_string_lossy());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 选择游戏目录时拒绝后续无法使用的联接() {
        use std::os::windows::process::CommandExt;
        let fixture = crate::windows_paths::test_support::LongPathDirectory::with_minimum_length(
            "selected-redirect", 0,
        );
        let target = fixture.path.join("actual");
        let link = fixture.path.join(".minecraft");
        std::fs::create_dir(&target).unwrap();
        let created = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(super::explorer_path(&link))
            .arg(super::explorer_path(&target))
            .creation_flags(0x08000000)
            .output().unwrap();
        assert!(created.status.success(), "{created:?}");
        let result = super::selected_game_directory(&fixture.path);
        std::fs::remove_dir(&link).unwrap();
        assert!(result.unwrap_err().contains("重解析点"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_java路径拒绝分号但普通文件名称仍可管理() {
        for path in [
            r"C:\游戏;备份\.minecraft",
            r"C:\游戏\.minecraft\versions\实例;测试\实例;测试.jar",
            r"C:\游戏\.minecraft\libraries\example\依赖;测试.jar",
            r"相对;路径\game.jar",
            r"C:\被归一化的;目录\..\game.jar",
        ] {
            let error = super::validate_java_classpath_path(std::path::Path::new(path), "游戏路径")
                .unwrap_err();
            assert!(error.contains("英文分号"), "{error}");
        }
        assert!(super::validate_java_classpath_path(
            std::path::Path::new(r"C:\我的游戏 空格\.minecraft\正常.jar"),
            "游戏路径"
        )
        .is_ok());
        assert_eq!(
            safe_path_name("可管理;文件.jar", "文件名").unwrap(),
            "可管理;文件.jar"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_safe_join拒绝设备名和备用数据流路径段() {
        let base = std::path::Path::new(r"C:\game");
        for relative in [
            "mods/CON",
            "mods/NUL.txt",
            "mods/foo:bar",
            "mods/foo.",
            "mods/foo ",
        ] {
            assert!(safe_join(base, relative).is_err(), "应拒绝 {relative}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn safe_join拒绝已有符号链接目录() {
        let root = std::env::temp_dir().join(format!("oaoi-safe-join-{}", std::process::id()));
        let outside = root.join("outside");
        let link = root.join("link");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(safe_join(&root, "link/file.jar").is_err());
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 旧取消名称可以取消唯一的跨目录任务() {
        let root = temp_dir("legacy-cancel");
        let display_name = format!("兼容取消-{}", std::process::id());
        let task_key = scoped_task_key(root.to_string_lossy().as_ref(), &display_name);
        let flag = try_register_cancel(&task_key).unwrap();

        cancel_modpack_install(display_name, None, None).unwrap();

        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&task_key);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn 两个目录的同名任务可以并存且旧接口拒绝误取消() {
        let first_root = temp_dir("parallel-task-a");
        let second_root = temp_dir("parallel-task-b");
        let display_name = format!("跨目录任务-{}", std::process::id());
        let first_key = scoped_task_key(first_root.to_string_lossy().as_ref(), &display_name);
        let second_key = scoped_task_key(second_root.to_string_lossy().as_ref(), &display_name);
        let first = try_register_cancel(&first_key).unwrap();
        let second = try_register_cancel(&second_key).unwrap();

        let error = cancel_modpack_install(display_name, None, None).unwrap_err();

        assert!(error.contains("多个不同游戏目录"));
        assert!(!first.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!second.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&first_key);
        unregister_cancel(&second_key);
        let _ = std::fs::remove_dir_all(first_root);
        let _ = std::fs::remove_dir_all(second_root);
    }

    #[test]
    fn 指定游戏目录只取消对应的同名任务() {
        let first_root = temp_dir("exact-cancel-a");
        let second_root = temp_dir("exact-cancel-b");
        let display_name = format!("精确取消-{}", std::process::id());
        let first_key = scoped_task_key(first_root.to_string_lossy().as_ref(), &display_name);
        let second_key = scoped_task_key(second_root.to_string_lossy().as_ref(), &display_name);
        let first = try_register_cancel(&first_key).unwrap();
        let second = try_register_cancel(&second_key).unwrap();

        cancel_modpack_install(
            display_name,
            Some(first_root.to_string_lossy().to_string()),
            None,
        )
        .unwrap();

        assert!(first.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!second.load(std::sync::atomic::Ordering::Relaxed));
        unregister_cancel(&first_key);
        unregister_cancel(&second_key);
        let _ = std::fs::remove_dir_all(first_root);
        let _ = std::fs::remove_dir_all(second_root);
    }

    #[test]
    fn 删除任务会阻止同目录新安装任务() {
        let root = temp_dir("delete-task-guard");
        let game_dir = root.to_string_lossy().to_string();
        let delete_key = try_register_delete_task(&game_dir, "测试实例").unwrap();
        let install_key = scoped_task_key(&game_dir, "另一个安装任务");

        assert!(try_register_cancel(&install_key).is_err());

        unregister_cancel(&delete_key);
        assert!(try_register_cancel(&install_key).is_ok());
        unregister_cancel(&install_key);
        let _ = std::fs::remove_dir_all(root);
    }

    struct DeletionTestDir(std::path::PathBuf);

    impl DeletionTestDir {
        fn new() -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "oaoi_delete_test_{}_{}",
                std::process::id(),
                unique
            ));
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir_all(root.join(".minecraft").join("versions")).unwrap();
            Self(root)
        }

        fn game_dir(&self) -> String {
            self.0.to_string_lossy().to_string()
        }

        fn version_dir(&self, name: &str) -> std::path::PathBuf {
            super::version_dir(&self.0.join(".minecraft"), name)
        }

        async fn delete_version(&self, name: &str) -> Result<super::DeleteVersionResult, String> {
            let identity = crate::mod_update::instance_directory_token(&self.version_dir(name))
                .unwrap()
                .unwrap();
            super::delete_version(self.game_dir(), name.to_string(), identity).await
        }

        fn write_version(&self, name: &str, json: &str) {
            let dir = self.version_dir(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(super::version_json_path(&dir, name), json).unwrap();
        }
    }

    impl Drop for DeletionTestDir {
        fn drop(&mut self) {
            // 清理前验证真实路径仍是系统临时目录的独立测试子目录。
            let root = self.0.canonicalize().unwrap();
            let temp = std::env::temp_dir().canonicalize().unwrap();
            assert_eq!(root.parent(), Some(temp.as_path()));
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi_delete_test_"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn 删除版本校验列表记录的实例身份() {
        let root = DeletionTestDir::new();
        let name = "同名实例";
        root.write_version(name, r#"{"id":"原实例"}"#);
        let directory = root.version_dir(name);
        let old_identity = crate::mod_update::instance_directory_token(&directory)
            .unwrap()
            .unwrap();
        let previous = directory.with_file_name("移出的实例");
        std::fs::rename(&directory, &previous).unwrap();
        root.write_version(name, r#"{"id":"新实例"}"#);

        let error = super::delete_version(root.game_dir(), name.to_string(), old_identity)
            .await
            .unwrap_err();
        assert!(error.contains("实例目录已变化"), "{error}");
        assert!(directory.is_dir());
        assert!(previous.is_dir());
        root.delete_version(name).await.unwrap();
        assert!(!directory.exists());
        assert!(previous.is_dir());
    }

    #[tokio::test]
    async fn 全角空白实例按原名继承并只删除指定目录() {
        let root = DeletionTestDir::new();
        root.write_version("基础", r#"{"id":"基础","marker":"plain"}"#);
        root.write_version("\u{3000}基础", r#"{"id":"　基础","marker":"spaced"}"#);
        root.write_version("子实例", r#"{"inheritsFrom":"　基础","jar":"　基础"}"#);
        let merged = super::load_merged_version_json(&root.0.join(".minecraft"), "子实例").unwrap();
        assert_eq!(merged.json["marker"], "spaced");
        assert_eq!(merged.jar_version, "\u{3000}基础");

        root.delete_version("基础").await.unwrap();
        assert!(!root.version_dir("基础").exists());
        let error = root.delete_version("\u{3000}基础").await.unwrap_err();
        assert!(error.contains("子实例"));
        root.delete_version("子实例").await.unwrap();
        root.write_version("基础", r#"{"id":"基础","marker":"preserved"}"#);
        root.delete_version("\u{3000}基础").await.unwrap();
        assert!(!root.version_dir("\u{3000}基础").exists());
        assert!(root.version_dir("基础").is_dir());
    }

    #[tokio::test]
    async fn 删除中断更新的实例后同名重建不会继承旧事务() {
        let root = DeletionTestDir::new();
        let name = "重建实例";
        let game_root = root.0.join(".minecraft");
        root.write_version(name, r#"{"id":"重建实例"}"#);
        root.write_version("其他实例", r#"{"id":"其他实例"}"#);
        let mods_dir = root.version_dir(name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let old_path = mods_dir.join("old.jar");
        let new_path = mods_dir.join("new.jar");
        std::fs::write(&old_path, b"old").unwrap();
        std::fs::write(&new_path, b"new").unwrap();
        let transaction =
            crate::mod_update::begin_online_mod_transaction(&game_root, name).unwrap();
        let backup = crate::mod_update::prepare_online_mod_replacement(
            &game_root,
            name,
            &transaction,
            &old_path,
            &new_path,
            &crate::downloader::fs::hash_file_sha1(&new_path).unwrap(),
            false,
        )
        .unwrap();
        std::fs::rename(&old_path, &backup).unwrap();
        std::fs::remove_file(&backup).unwrap();
        crate::mod_update::begin_online_mod_transaction(&game_root, "其他实例").unwrap();

        root.delete_version(name).await.unwrap();
        assert!(!root.version_dir(name).exists());
        root.write_version(name, r#"{"id":"重建实例"}"#);
        std::fs::create_dir_all(&mods_dir).unwrap();
        assert!(
            !crate::mod_update::recover_uncommitted_mod_update_transaction(
                &game_root, name, &mods_dir,
            )
            .unwrap()
        );
        assert!(crate::mod_update::begin_online_mod_transaction(&game_root, name).is_ok());
        assert!(crate::mod_update::begin_online_mod_transaction(&game_root, "其他实例").is_err());
    }

    #[tokio::test]
    async fn 删除版本拒绝继承和显式_jar_依赖并保留文件() {
        let root = DeletionTestDir::new();
        root.write_version("基础版本", r#"{"id":"基础版本"}"#);
        root.write_version(
            "Fabric实例",
            r#"{"id":"外部启动器的内部ID","inheritsFrom":"基础版本"}"#,
        );
        root.write_version("Jar实例", r#"{"jar":"基础版本","downloads":{"client":{}}}"#);

        let error = root.delete_version("基础版本").await.unwrap_err();

        assert!(error.contains("Fabric实例"));
        assert!(error.contains("Jar实例"));
        for name in ["基础版本", "Fabric实例", "Jar实例"] {
            assert!(root
                .version_dir(name)
                .join(format!("{name}.json"))
                .is_file());
        }
        let install_key = scoped_task_key(&root.game_dir(), "后续安装");
        assert!(try_register_cancel(&install_key).is_ok());
        unregister_cancel(&install_key);
    }

    #[tokio::test]
    async fn 删除版本保护多层继承且允许从叶子依次删除() {
        let root = DeletionTestDir::new();
        root.write_version("base", r#"{"id":"base"}"#);
        root.write_version("middle", r#"{"inheritsFrom":"base"}"#);
        root.write_version("leaf", r#"{"inheritsFrom":"middle"}"#);
        root.write_version(
            "standalone",
            r#"{"id":"base","mcVersion":"base","clientVersion":"base","downloads":{"client":{}}}"#,
        );
        let cache_dir = root.version_dir("cache");
        std::fs::create_dir(&cache_dir).unwrap();
        std::fs::write(cache_dir.join("metadata.json"), "{ broken cache").unwrap();

        for (name, dependent) in [("base", "middle"), ("middle", "leaf")] {
            let error = root.delete_version(name).await.unwrap_err();
            assert!(error.contains(dependent));
            assert!(root.version_dir(name).is_dir());
        }
        for name in ["leaf", "middle", "base"] {
            root.delete_version(name).await.unwrap();
            assert!(!root.version_dir(name).exists());
        }
        assert!(root.version_dir("standalone").is_dir());
        assert!(cache_dir.is_dir());
    }

    #[tokio::test]
    async fn 删除版本无法读取依赖时报告路径并允许清理损坏目标() {
        let root = DeletionTestDir::new();
        root.write_version("base", r#"{"id":"base"}"#);
        root.write_version("broken", "{ invalid json");
        let error = root.delete_version("base").await.unwrap_err();
        assert!(error.contains("无法确认版本依赖"));
        assert!(error.contains("broken.json"));
        assert!(root.version_dir("base").is_dir());
        root.delete_version("broken").await.unwrap();

        // 用同名目录模拟配置读取失败，避免依赖系统权限设置。
        std::fs::create_dir_all(root.version_dir("unreadable").join("unreadable.json")).unwrap();
        let error = root.delete_version("base").await.unwrap_err();
        assert!(error.contains("读取"));
        assert!(error.contains("unreadable.json"));
        assert!(root.version_dir("base").is_dir());
        root.delete_version("unreadable").await.unwrap();
        root.delete_version("base").await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn 删除版本按_windows_大小写规则匹配依赖并跳过目标自身() {
        let root = DeletionTestDir::new();
        root.write_version("ParentBase", "{ invalid target json");
        root.write_version("child", r#"{"inheritsFrom":"parentbase"}"#);
        root.write_version("jar-child", r#"{"jar":"PARENTBASE"}"#);

        let error = root.delete_version("PARENTBASE").await.unwrap_err();
        assert!(error.contains("child"));
        assert!(error.contains("jar-child"));
        assert!(!error.contains("无法确认版本依赖"));
        assert!(root.version_dir("ParentBase").is_dir());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn 删除版本保护小写相同但实际不同目录的继承和_jar_引用() {
        for field in ["inheritsFrom", "jar"] {
            let root = DeletionTestDir::new();
            root.write_version("K", r#"{"id":"K"}"#);
            let mut dependent = serde_json::Map::new();
            dependent.insert(field.to_string(), serde_json::json!("k"));
            root.write_version("K", &serde_json::Value::Object(dependent).to_string());
            assert_ne!(
                root.version_dir("K").canonicalize().unwrap(),
                root.version_dir("K").canonicalize().unwrap()
            );

            let error = root.delete_version("K").await.unwrap_err();
            assert!(error.contains("K"), "{error}");
            assert!(root.version_dir("K").is_dir());
            assert!(root.version_dir("K").is_dir());

            for name in ["K", "K"] {
                root.delete_version(name).await.unwrap();
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn 删除版本不会将独立同小写目录的引用误算到目标上() {
        let root = DeletionTestDir::new();
        root.write_version("K", r#"{"id":"K"}"#);
        root.write_version("K", r#"{"id":"K"}"#);
        root.write_version("child", r#"{"inheritsFrom":"k","jar":"missing"}"#);

        root.delete_version("K").await.unwrap();
        assert!(!root.version_dir("K").exists());
        assert!(root.version_dir("K").is_dir());
        assert!(root.version_dir("child").is_dir());
        assert!(root
            .delete_version("K")
            .await
            .unwrap_err()
            .contains("child"));
    }

    #[test]
    fn set_minecraft_language_only_replaces_lang_line() {
        let dir = temp_dir("replace_lang");
        let options = dir.join("options.txt");
        std::fs::write(
            &options,
            "fov:0.0\nlang:en_us\nrenderDistance:12\nkey_key.attack:key.mouse.left\n",
        )
        .unwrap();

        set_minecraft_language(&dir, "zh_cn").unwrap();

        let updated = std::fs::read_to_string(&options).unwrap();
        assert!(updated.contains("fov:0.0\n"));
        assert!(updated.contains("lang:zh_cn\n"));
        assert!(updated.contains("renderDistance:12\n"));
        assert!(updated.contains("key_key.attack:key.mouse.left\n"));
        assert!(!updated.contains("lang:en_us"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_minecraft_language_appends_lang_when_missing() {
        let dir = temp_dir("append_lang");
        let options = dir.join("options.txt");
        std::fs::write(&options, "fov:0.0\nrenderDistance:12\n").unwrap();

        set_minecraft_language(&dir, "zh_cn").unwrap();

        let updated = std::fs::read_to_string(&options).unwrap();
        assert!(updated.contains("fov:0.0\n"));
        assert!(updated.contains("renderDistance:12\n"));
        assert!(updated.contains("lang:zh_cn\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_merged_version_json_merges_parent_libraries_and_arguments() {
        let root = temp_dir("merge_version");
        let dir = root.join(".minecraft");
        let versions = dir.join("versions");
        let parent_dir = versions.join("1.20.1");
        let child_dir = versions.join("fabric-test");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(
            parent_dir.join("1.20.1.json"),
            r#"{
                "id":"1.20.1",
                "mainClass":"net.minecraft.client.main.Main",
                "assetIndex":{"id":"5"},
                "javaVersion":{"majorVersion":17},
                "downloads":{"client":{"url":"https://example.invalid/client.jar"}},
                "libraries":[{"name":"parent:library:1"}],
                "arguments":{"jvm":["-Dparent=true"],"game":["--parent"]}
            }"#,
        )
        .unwrap();
        std::fs::write(
            child_dir.join("fabric-test.json"),
            r#"{
                "id":"fabric-test",
                "inheritsFrom":"1.20.1",
                "mainClass":"net.fabricmc.loader.impl.launch.knot.KnotClient",
                "libraries":[{"name":"child:library:1"}],
                "arguments":{"jvm":["-Dchild=true"],"game":["--child"]}
            }"#,
        )
        .unwrap();

        let merged = load_merged_version_json(&dir, "fabric-test").unwrap();
        assert_eq!(merged.jar_version, "1.20.1");
        assert_eq!(
            merged.json["mainClass"].as_str(),
            Some("net.fabricmc.loader.impl.launch.knot.KnotClient")
        );
        assert_eq!(merged.json["libraries"].as_array().unwrap().len(), 2);
        assert_eq!(merged.json["arguments"]["jvm"].as_array().unwrap().len(), 2);
        assert_eq!(merged.json["assetIndex"]["id"].as_str(), Some("5"));
        assert_eq!(merged.json["clientVersion"].as_str(), Some("1.20.1"));
        assert_eq!(super::version_java_major(&merged.json), Some(17));
        let instances = list_installed_versions_blocking(&dir.to_string_lossy(), false, None).unwrap();
        assert_eq!(
            instances
                .iter()
                .find(|instance| instance.name == "fabric-test")
                .unwrap()
                .java_major,
            Some(17)
        );
        assert!(merged.json.get("inheritsFrom").is_none());
        let child_on_disk = std::fs::read_to_string(child_dir.join("fabric-test.json")).unwrap();
        assert!(!child_on_disk.contains("clientVersion"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 继承库在启动修复前由子版本按坐标覆盖() {
        let dir = temp_dir("merge-library-override");
        let parent_dir = dir.join("versions").join("parent");
        let child_dir = dir.join("versions").join("child");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(
            parent_dir.join("parent.json"),
            r#"{
                "id":"parent",
                "mainClass":"example.Parent",
                "libraries":[
                    {"name":"example:shared:1","downloads":{"artifact":{"path":"example/shared/1/shared-1.jar","url":"https://parent.invalid/shared.jar"}}},
                    {"name":"example:shared:1:natives-windows"},
                    {"name":"example:parent-only:1"}
                ]
            }"#,
        )
        .unwrap();
        std::fs::write(
            child_dir.join("child.json"),
            r#"{
                "id":"child",
                "inheritsFrom":"parent",
                "mainClass":"example.Child",
                "libraries":[
                    {"name":"example:shared:2","downloads":{"artifact":{"path":"example/shared/2/shared-2.jar","url":"https://child.invalid/shared.jar"}}},
                    {"name":"example:shared:2:natives-windows"},
                    {"name":"example:shared:2:client"}
                ]
            }"#,
        )
        .unwrap();

        let merged = load_merged_version_json(&dir, "child").unwrap();
        let names = merged.json["libraries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|library| library["name"].as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                "example:shared:2",
                "example:shared:2:natives-windows",
                "example:parent-only:1",
                "example:shared:2:client"
            ]
        );
        assert!(!merged.json.to_string().contains("parent.invalid"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_无效子库不能遮蔽父库且有效_classifier_仍可覆盖() {
        let parent = vec![
            serde_json::json!({
                "name":"example:shared:1",
                "url":"https://parent.invalid/shared.jar",
                "rules":[{"action":"allow","os":{"name":"windows"}}]
            }),
            serde_json::json!({
                "name":"example:shared:1:natives-windows",
                "url":"https://parent.invalid/native.jar",
                "rules":[{"action":"allow","os":{"name":"windows"}}]
            }),
        ];
        let child = vec![
            serde_json::json!({
                "name":"example:shared:2",
                "url":"https://child.invalid/linux-only.jar",
                "rules":[{"action":"allow","os":{"name":"linux"}}]
            }),
            serde_json::json!({
                "name":"example:shared:2:natives-windows",
                "url":"https://child.invalid/native.jar",
                "rules":[{"action":"allow","os":{"name":"windows"}}]
            }),
            serde_json::json!({
                "name":"example:shared:2:client",
                "url":"https://child.invalid/client.jar",
                "rules":[{"action":"allow","os":{"name":"windows"}}]
            }),
        ];

        let merged = merge_version_libraries_for_os(parent, child, "windows", None);
        let names = merged
            .iter()
            .filter_map(|library| library["name"].as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                "example:shared:1",
                "example:shared:2:natives-windows",
                "example:shared:2:client"
            ]
        );
        assert_eq!(
            merged[0]["url"].as_str(),
            Some("https://parent.invalid/shared.jar")
        );
        assert_eq!(
            merged[1]["url"].as_str(),
            Some("https://child.invalid/native.jar")
        );
    }

    #[test]
    fn linux_有效子库覆盖父库且无效_classifier_不能遮蔽父库() {
        let parent = vec![
            serde_json::json!({
                "name":"example:shared:1",
                "url":"https://parent.invalid/shared.jar",
                "rules":[{"action":"allow","os":{"name":"linux"}}]
            }),
            serde_json::json!({
                "name":"example:shared:1:natives-linux",
                "url":"https://parent.invalid/native.jar",
                "rules":[{"action":"allow","os":{"name":"linux"}}]
            }),
        ];
        let child = vec![
            serde_json::json!({
                "name":"example:shared:2",
                "url":"https://child.invalid/shared.jar",
                "rules":[{"action":"allow","os":{"name":"linux"}}]
            }),
            serde_json::json!({
                "name":"example:shared:2:natives-linux",
                "url":"https://child.invalid/windows-only.jar",
                "rules":[{"action":"allow","os":{"name":"windows"}}]
            }),
        ];

        let merged = merge_version_libraries_for_os(parent, child, "linux", None);
        let names = merged
            .iter()
            .filter_map(|library| library["name"].as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec!["example:shared:2", "example:shared:1:natives-linux"]
        );
        assert_eq!(
            merged[0]["url"].as_str(),
            Some("https://child.invalid/shared.jar")
        );
        assert_eq!(
            merged[1]["url"].as_str(),
            Some("https://parent.invalid/native.jar")
        );
    }

    #[test]
    fn nested_inheritance_keeps_parent_client_version() {
        let dir = temp_dir("nested-inheritance");
        let parent_dir = dir.join("versions").join("custom-parent");
        let child_dir = dir.join("versions").join("custom-child");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(
            parent_dir.join("custom-parent.json"),
            r#"{
                "id":"custom-parent",
                "clientVersion":"1.20.1",
                "downloads":{"client":{"url":"https://example.invalid/client.jar"}},
                "mainClass":"example.Parent"
            }"#,
        )
        .unwrap();
        std::fs::write(
            child_dir.join("custom-child.json"),
            r#"{
                "id":"custom-child",
                "inheritsFrom":"custom-parent",
                "mainClass":"example.Child"
            }"#,
        )
        .unwrap();

        let merged = load_merged_version_json(&dir, "custom-child").unwrap();

        assert_eq!(merged.json["clientVersion"].as_str(), Some("1.20.1"));
        assert!(merged.json.get("inheritsFrom").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 单个损坏版本不会隐藏其他正常版本() {
        let root = temp_dir("list-partial-error");
        let versions = root.join(".minecraft").join("versions");
        let good = versions.join("1.20.1");
        let bad = versions.join("broken");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(
            good.join("1.20.1.json"),
            r#"{"id":"1.20.1","mainClass":"net.minecraft.client.main.Main"}"#,
        )
        .unwrap();
        std::fs::write(bad.join("broken.json"), "{ invalid json").unwrap();

        let versions = list_installed_versions_blocking(&root.to_string_lossy(), false, None).unwrap();

        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].name, "1.20.1");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 待提交实例隐藏并禁止启动读配置和打开目录() {
        let fixture = DeletionTestDir::new();
        let game_dir = fixture.game_dir();
        let name = "待提交";
        fixture.write_version(name, r#"{"id":"1.20.1"}"#);
        let root = fixture.version_dir(name);
        let marker = root.join(".oaoi_installing");
        std::fs::write(&marker, "installing").unwrap();
        let identity = crate::mod_update::instance_directory_token(&root).unwrap().unwrap();
        assert!(list_installed_versions_blocking(&game_dir, false, None)
            .unwrap()
            .is_empty());
        assert!(super::load_merged_version_json(&fixture.0.join(".minecraft"), name).is_err());
        assert!(super::prepare_instance_folder(&game_dir, name, "mods", Some(&identity)).is_err());
        assert!(super::check_instance_name_occupied(&game_dir, name).unwrap());

        std::fs::remove_file(marker).unwrap();
        assert_eq!(
            list_installed_versions_blocking(&game_dir, false, None)
                .unwrap()
                .len(),
            1
        );
        super::prepare_instance_folder(&game_dir, name, "mods", Some(&identity)).unwrap();
        std::fs::remove_dir(root.join("mods")).unwrap();
        std::fs::remove_file(super::version_json_path(&root, name)).unwrap();
        std::fs::remove_dir(&root).unwrap();
        assert!(super::prepare_instance_folder(&game_dir, name, "mods", Some(&identity)).is_err());
        assert!(!root.exists());
    }

    #[test]
    fn 同名替换后旧身份不能打开或创建实例子目录() {
        let fixture = DeletionTestDir::new();
        let name = "同名实例";
        let config = r#"{"id":"1.20.1"}"#;
        fixture.write_version(name, config);
        let directory = fixture.version_dir(name);
        let identity = crate::mod_update::instance_directory_token(&directory).unwrap().unwrap();
        std::fs::rename(&directory, directory.with_file_name("移出的实例")).unwrap();
        fixture.write_version(name, config);

        let error = super::prepare_instance_folder(&fixture.game_dir(), name, "mods", Some(&identity))
            .unwrap_err();
        assert!(error.contains("实例目录已变化"));
        assert!(!directory.join("mods").exists());
    }

    #[test]
    fn 创建安装目录同时发布标记且保留已有目录() {
        let fixture = DeletionTestDir::new();
        let dir = fixture.version_dir("待安装");
        let marker = "pid=123\nversion=test\n";
        super::create_pending_instance_directory(&dir, marker, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(super::INSTANCE_INSTALL_MARKER)).unwrap(),
            marker
        );
        let error = super::create_pending_instance_directory(&dir, "other", None).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(dir.join(super::INSTANCE_INSTALL_MARKER)).unwrap(),
            marker
        );
        assert_eq!(std::fs::read_dir(dir.parent().unwrap()).unwrap().count(), 1);
        let staging = dir
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("launcher-data/instance-staging");
        assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    }

    #[test]
    fn 活动整合包只隐藏自身实例且不隐藏同目录旧中断() {
        let fixture = DeletionTestDir::new();
        let game_dir = fixture.game_dir();
        let previous = fixture.version_dir("上次安装");
        let active = fixture.version_dir("整合包实际实例名");
        let marker = format!("pid={}\n", std::process::id());
        let task = scoped_task_key(&game_dir, "另一个归档文件名.mrpack");
        super::create_pending_instance_directory(&previous, &marker, None).unwrap();
        try_register_cancel(&task).unwrap();
        let created = super::create_pending_instance_directory(&active, &marker, Some(&task));
        let during = super::list_interrupted_instances_blocking(&game_dir);
        unregister_cancel(&task);
        created.unwrap();
        let during = during.unwrap();
        assert_eq!(during.len(), 1);
        assert_eq!(during[0].name, "上次安装");
        assert_eq!(
            super::list_interrupted_instances_blocking(&game_dir)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn 实例发布尚未返回时其它目录仍能登记和取消安装() {
        let first = DeletionTestDir::new();
        let other = DeletionTestDir::new();
        let path = first.version_dir("待发布");
        let task = scoped_task_key(&first.game_dir(), "待发布");
        let unrelated = scoped_task_key(&other.game_dir(), "可取消");
        try_register_cancel(&task).unwrap();
        let (reached, reached_rx) = std::sync::mpsc::channel();
        let (proceed, proceed_rx) = std::sync::mpsc::channel();
        let publisher = std::thread::spawn(move || {
            super::INSTALL_TASK_TEST_CHECKPOINT.with(|checkpoint| {
                *checkpoint.borrow_mut() = Some(Box::new(move |stage| {
                    if stage == "before-instance-publish" {
                        reached.send(()).unwrap();
                        proceed_rx.recv().unwrap();
                    }
                }));
            });
            let marker = super::instance_install_marker("version=test");
            let result = super::create_pending_instance_directory(&path, &marker, Some(&task));
            unregister_cancel(&task);
            result
        });
        let timeout = std::time::Duration::from_secs(5);
        reached_rx.recv_timeout(timeout).unwrap();
        let (reported, reported_rx) = std::sync::mpsc::channel();
        let concurrent = std::thread::spawn(move || {
            let flag = try_register_cancel(&unrelated).unwrap();
            cancel_install_task(&unrelated).unwrap();
            unregister_cancel(&unrelated);
            reported.send(flag.load(std::sync::atomic::Ordering::Relaxed)).unwrap();
        });
        let result = reported_rx.recv_timeout(timeout);
        proceed.send(()).unwrap();
        publisher.join().unwrap().unwrap();
        concurrent.join().unwrap();
        assert!(result.expect("发布目录前不得继续持有全局任务状态锁"));
    }

    #[cfg(windows)]
    #[test]
    fn 共享路径持有安装锁期间不显示中断实例() {
        let fixture = DeletionTestDir::new();
        let local = fixture.game_dir();
        let Some(remote) = crate::windows_paths::test_support::unc_alias(&fixture.0) else {
            return;
        };
        let remote = remote.to_str().unwrap();
        let name = "共享安装";
        let dir = fixture.version_dir(name);
        let legacy = super::InstanceInstallMarker {
            contents: "pid=42\nversion=test\n".into(),
            modified: std::time::UNIX_EPOCH,
        };
        assert_eq!(legacy.local_owner(std::path::Path::new(remote)), None);
        let shared = super::InstanceInstallMarker {
            contents: format!("{}{}", legacy.contents, super::INSTANCE_SHARED_LOCK_MARKER),
            modified: legacy.modified,
        };
        assert_eq!(shared.local_owner(&dir), None);
        super::create_pending_instance_directory(&dir, &legacy.contents, None).unwrap();
        let lock = crate::mod_manager::mod_mutation_lock(&local, name).unwrap();
        let guard = lock.try_lock().unwrap();
        assert!(super::list_interrupted_instances_blocking(remote).unwrap().is_empty());
        drop(guard);
        assert_eq!(super::list_interrupted_instances_blocking(remote).unwrap()[0].name, name);
        eprintln!("已验证 UNC 下的中断安装列表识别共享锁");
    }

    #[test]
    fn 恢复安装只发布最终配置和客户端均通过校验的实例() {
        let fixture = DeletionTestDir::new();
        let game_dir = fixture.game_dir();
        let name = "待发布";
        let dir = fixture.version_dir(name);
        let marker = dir.join(super::INSTANCE_INSTALL_MARKER);
        let jar = super::version_jar_path(&dir, name);
        let json = super::version_json_path(&dir, name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&marker, format!("pid={}\n", std::process::id())).unwrap();
        std::fs::write(&jar, b"client").unwrap();
        let version = serde_json::json!({
            "id": "1.21.1",
            "mainClass": "net.minecraft.client.main.Main",
            "downloads": {"client": {"sha1": crate::downloader::fs::hash_file_sha1(&jar).unwrap()}}
        });
        super::commit_instance_install_version(&dir, name, &version).unwrap();

        let saved_config = std::fs::read(&json).unwrap();
        std::fs::write(&json, b"{}").unwrap();
        assert!(!super::list_interrupted_instances_blocking(&game_dir).unwrap()[0].can_complete);
        assert!(super::recover_interrupted_instance_blocking(
            &game_dir,
            name,
            super::InterruptedInstallAction::Complete,
            &super::interrupted_install_attempt(&dir).unwrap().unwrap().1,
        )
        .is_err());
        assert!(marker.exists());

        std::fs::write(&json, saved_config).unwrap();
        std::fs::write(&jar, b"broken").unwrap();
        assert!(!super::list_interrupted_instances_blocking(&game_dir).unwrap()[0].can_complete);
        std::fs::write(&jar, b"client").unwrap();
        let list = super::list_interrupted_instances_blocking(&game_dir).unwrap();
        assert_eq!(list[0].name, name);
        assert!(list[0].can_complete);
        let completed = super::recover_interrupted_instance_blocking(
            &game_dir,
            name,
            super::InterruptedInstallAction::Complete,
            list[0].install_attempt.as_deref().unwrap(),
        )
        .unwrap();
        assert!(completed.completed);
        assert!(!marker.exists());
        assert_eq!(
            list_installed_versions_blocking(&game_dir, false, None).unwrap()[0].name,
            name
        );
    }

    #[test]
    fn 只有长度的中断实例不能发布损坏的客户端归档() {
        let fixture = DeletionTestDir::new();
        let name = "旧清单";
        let dir = fixture.version_dir(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(super::INSTANCE_INSTALL_MARKER), format!("pid={}\n", std::process::id())).unwrap();
        let jar = super::version_jar_path(&dir, name);
        std::fs::write(&jar, b"broken jar").unwrap();
        let config = serde_json::json!({"id":name, "mainClass":"Main", "downloads":{"client":{"size":10}}});
        super::commit_instance_install_version(&dir, name, &config).unwrap();
        let marker = super::read_instance_install_marker(&dir).unwrap().unwrap();
        assert!(!marker.can_complete(&dir, name).unwrap());
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
        archive.start_file("client.class", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut archive, b"client").unwrap();
        drop(archive.finish().unwrap());
        let mut config = config;
        config["downloads"]["client"]["size"] = serde_json::Value::from(std::fs::metadata(&jar).unwrap().len());
        super::commit_instance_install_version(&dir, name, &config).unwrap();
        assert!(super::read_instance_install_marker(&dir).unwrap().unwrap().can_complete(&dir, name).unwrap());
    }

    #[test]
    fn 保留中断安装整目录并释放原名称() {
        let fixture = DeletionTestDir::new();
        let game_dir = fixture.game_dir();
        let name = "未提交";
        fixture.write_version(name, r#"{"id":"由安装源提前写入"}"#);
        let dir = fixture.version_dir(name);
        std::fs::write(dir.join(super::INSTANCE_INSTALL_MARKER), "installing").unwrap();
        std::fs::create_dir(dir.join("saves")).unwrap();
        std::fs::write(dir.join("saves").join("存档.dat"), b"saved world").unwrap();
        assert!(!super::list_interrupted_instances_blocking(&game_dir).unwrap()[0].can_complete);
        let task = super::scoped_task_key(&game_dir, name);
        super::try_register_cancel(&task).unwrap();
        let attempt = super::interrupted_install_attempt(&dir).unwrap().unwrap().1;
        let blocked = super::recover_interrupted_instance_blocking(
            &game_dir,
            name,
            super::InterruptedInstallAction::Keep,
            &attempt,
        );
        super::unregister_cancel(&task);
        assert!(blocked.is_err());
        assert!(dir.is_dir());
        let retained = super::recover_interrupted_instance_blocking(
            &game_dir,
            name,
            super::InterruptedInstallAction::Keep,
            &attempt,
        )
        .unwrap();
        assert!(!retained.completed);
        assert!(!super::check_instance_name_occupied(&game_dir, name).unwrap());
        let retained = std::path::PathBuf::from(retained.retained_path.unwrap());
        assert_eq!(
            std::fs::read(retained.join("saves").join("存档.dat")).unwrap(),
            b"saved world"
        );
        assert!(retained.join(super::INSTANCE_INSTALL_MARKER).is_file());
    }

    #[test]
    fn 旧安装标记不能释放同名目录中的新安装() {
        let fixture = DeletionTestDir::new();
        let name = "再次安装";
        let dir = fixture.version_dir(name);
        std::fs::create_dir(&dir).unwrap();
        let marker = dir.join(super::INSTANCE_INSTALL_MARKER);
        std::fs::write(&marker, "installing").unwrap();
        let attempt = super::interrupted_install_attempt(&dir).unwrap().unwrap().1;
        std::fs::rename(&marker, dir.join("old")).unwrap();
        std::fs::write(&marker, "installing").unwrap();
        let result = super::recover_interrupted_instance_blocking(&fixture.game_dir(), name, super::InterruptedInstallAction::Keep, &attempt);
        assert!(result.err().unwrap().contains("安装记录已变化"));
        assert!(marker.is_file());
    }

    #[test]
    fn 全部版本损坏时返回诊断错误() {
        let root = temp_dir("list-all-invalid");
        let bad = root.join(".minecraft").join("versions").join("broken");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("broken.json"), "{ invalid json").unwrap();

        let error = match list_installed_versions_blocking(&root.to_string_lossy(), false, None) {
            Err(error) => error,
            Ok(_) => panic!("损坏版本不应返回空的成功结果"),
        };

        assert!(error.contains("未能读取任何有效版本"));
        assert!(error.contains("broken.json"));
        let visible = list_installed_versions_blocking(&root.to_string_lossy(), true, None).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "broken");
        let issue = visible[0].config_issue.as_ref().unwrap();
        assert!(issue.path.ends_with("broken.json"));
        assert!(issue.message.contains("解析版本配置失败"));
        assert_eq!(
            super::prepare_instance_folder(&root.to_string_lossy(), "broken", "", None).unwrap(),
            bad.canonicalize().unwrap()
        );
        assert!(super::check_instance_name_occupied(&root.to_string_lossy(), "broken").unwrap());
        assert!(!super::check_instance_name_occupied(&root.to_string_lossy(), "new").unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 启动查询只读取所选实例的配置() {
        let root = DeletionTestDir::new();
        root.write_version("broken", "{ invalid json");
        let game_dir = root.game_dir();
        assert!(list_installed_versions_blocking(&game_dir, false, Some("selected"))
            .unwrap()
            .is_empty());

        root.write_version(
            "selected",
            r#"{"id":"selected","mainClass":"example.Main","javaVersion":{"majorVersion":21}}"#,
        );
        let selected = list_installed_versions_blocking(&game_dir, true, Some("selected")).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "selected");
        assert_eq!(selected[0].java_major, Some(21));
        assert!(selected[0].instance_identity.is_some());
        assert!(selected[0].config_issue.is_none());
    }

    #[test]
    fn 父版本缺失时在实例管理中标记配置问题() {
        let root = DeletionTestDir::new();
        root.write_version("child", r#"{"id":"child","inheritsFrom":"missing-parent"}"#);
        let game_dir = root.game_dir();
        let list = list_installed_versions_blocking(&game_dir, true, None).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "child");
        let issue = list[0].config_issue.as_ref().unwrap();
        assert!(issue.path.ends_with("child.json"));
        assert!(issue.message.contains("missing-parent.json"));
        assert!(
            list_installed_versions_blocking(&game_dir, false, None).unwrap()[0]
                .config_issue
                .is_none()
        );
    }

    #[test]
    fn 诊断区分无效父配置与继承后的主类缺失() {
        let root = DeletionTestDir::new();
        let game_dir = root.game_dir();
        root.write_version("child", r#"{"inheritsFrom":"base"}"#);
        root.write_version("base", "[]");
        let child_issue = || {
            list_installed_versions_blocking(&game_dir, true, None)
                .unwrap()
                .into_iter()
                .find(|item| item.name == "child")
                .unwrap()
                .config_issue
        };
        let message = child_issue().unwrap().message;
        assert!(message.contains("base.json"));
        assert!(message.contains("JSON 对象"));

        root.write_version("base", r#"{"mainClass":"    "}"#);
        assert!(child_issue().unwrap().message.contains("mainClass"));
        root.write_version("base", r#"{"mainClass":" example.Main "}"#);
        assert!(child_issue().is_none());
        let merged =
            load_merged_version_json(&super::resolve_game_dir(&game_dir), "child").unwrap();
        assert_eq!(
            super::version_main_class(&merged.json).unwrap(),
            "example.Main"
        );
    }

    #[test]
    fn 新装_loader_保留原版架构候选直到启动() {
        let mut base = serde_json::json!({
            "libraries": [{"name":"example:bridge:1"}]
        });
        let loader = serde_json::json!({
            "libraries": [
                {"name":"example:bridge:2", "rules":[{"action":"allow","os":{"arch":"arm64"}}]}
            ],
        });
        crate::installer::merge_loader_install_result(&mut base, &loader).unwrap();
        let candidates = base["libraries"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        for (arch, expected) in [
            ("x86_64", "example:bridge:1"),
            ("arm64", "example:bridge:2"),
        ] {
            let merged = merge_version_libraries_for_os(
                Vec::new(),
                candidates.clone(),
                "windows",
                Some(arch),
            );
            assert_eq!(merged.len(), 1);
            assert_eq!(merged[0]["name"], expected);
        }
    }

    #[test]
    fn 缺少配置的残留实例仍在管理列表中可见() {
        let root = DeletionTestDir::new();
        let damaged = root.version_dir("missing-config");
        std::fs::create_dir_all(damaged.join("saves")).unwrap();
        std::fs::create_dir(root.version_dir("unrelated-cache")).unwrap();
        let game_dir = root.game_dir();

        let items = list_installed_versions_blocking(&game_dir, true, None).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "missing-config");
        let issue = items[0].config_issue.as_ref().unwrap();
        assert!(issue.path.ends_with("missing-config.json"));
        assert!(issue.message.contains("缺少版本配置"));
        assert_eq!(
            super::prepare_instance_folder(&game_dir, "missing-config", "", None).unwrap(),
            damaged.canonicalize().unwrap()
        );
        assert!(super::prepare_instance_folder(
            &game_dir, "missing-config", "saves", items[0].instance_identity.as_deref(),
        ).is_err());
        assert!(list_installed_versions_blocking(&game_dir, false, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn 读取失败的安装标记仍提供实例目录入口() {
        let root = DeletionTestDir::new();
        root.write_version("broken-install", r#"{"id":"broken-install"}"#);
        let dir = root.version_dir("broken-install");
        std::fs::create_dir(dir.join(super::INSTANCE_INSTALL_MARKER)).unwrap();
        let game_dir = root.game_dir();
        assert!(list_installed_versions_blocking(&game_dir, true, None)
            .unwrap()
            .is_empty());
        let entries = super::list_interrupted_instances_blocking(&game_dir).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "broken-install");
        assert!(!entries[0].can_complete);
        assert!(entries[0]
            .diagnostic
            .as_deref()
            .unwrap()
            .contains("不是普通文件"));
        assert_eq!(
            super::prepare_interrupted_instance_folder(&game_dir, "broken-install").unwrap(),
            dir.canonicalize().unwrap()
        );
    }
}

fn count_instance_mods(instance_dir: &std::path::Path) -> Result<u32, String> {
    let mods_dir = instance_dir.join("mods");
    if !mods_dir.exists() {
        return Ok(0);
    }
    let entries = std::fs::read_dir(&mods_dir)
        .map_err(|error| format!("读取 Mod 目录失败 {}: {}", mods_dir.display(), error))?;
    let mut count = 0_u32;
    for entry in entries {
        let entry = entry
            .map_err(|error| format!("读取 Mod 目录项失败 {}: {}", mods_dir.display(), error))?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.ends_with(".jar") || name.ends_with(".zip") {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}

fn estimate_memory_by_mod_count(mod_count: u32) -> u32 {
    if mod_count == 0 {
        2048
    } else if mod_count <= 50 {
        4096
    } else if mod_count <= 150 {
        6144
    } else if mod_count <= 250 {
        8192
    } else {
        10240
    }
}

fn version_number_parts(version: &str) -> Vec<u32> {
    let mut parts = Vec::new();
    let mut current = String::new();
    for ch in version.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if ch == '.' {
            if !current.is_empty() {
                if let Ok(value) = current.parse::<u32>() {
                    parts.push(value);
                }
                current.clear();
            }
        } else {
            break;
        }
    }
    if !current.is_empty() {
        if let Ok(value) = current.parse::<u32>() {
            parts.push(value);
        }
    }
    parts
}

fn compare_mc_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let a_parts = version_number_parts(a);
    let b_parts = version_number_parts(b);
    if a_parts.is_empty() || b_parts.is_empty() {
        return a_parts.is_empty().cmp(&b_parts.is_empty());
    }
    let max_len = a_parts.len().max(b_parts.len());
    for index in 0..max_len {
        let left = a_parts.get(index).copied().unwrap_or(0);
        let right = b_parts.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            std::cmp::Ordering::Equal => {}
            ordering => return ordering,
        }
    }
    a.cmp(b)
}

fn is_version_named_instance(name: &str) -> bool {
    name.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        && !version_number_parts(name).is_empty()
}

pub fn cf_api_key() -> String {
    crate::secrets::get_cf_api_key()
}

pub(crate) fn infer_mc_version(json: &serde_json::Value) -> String {
    resolve_game_mc_version(json).unwrap_or_else(|| "unknown".to_string())
}

fn explicit_mc_version(json: &serde_json::Value) -> Option<&str> {
    ["clientVersion", "mcVersion"].into_iter().find_map(|key| {
        json[key].as_str().map(str::trim).filter(|version| !version.is_empty())
    })
}

fn declared_mc_version(json: &serde_json::Value) -> Option<String> {
    if let Some(version) = explicit_mc_version(json) {
        return Some(version.to_string());
    }
    json
        .get("libraries")
        .and_then(|v| v.as_array())
        .and_then(|libraries| {
            libraries.iter().find_map(|lib| {
                let name = lib["name"].as_str()?;
                let version = if let Some(coordinate) = name.strip_prefix("net.fabricmc:intermediary:") {
                    coordinate.split(':').next()?.trim()
                } else {
                    let coordinate = name.strip_prefix("net.minecraftforge:forge:")?;
                    let (version, _) = coordinate.split_once('-')?;
                    let version = version.trim();
                    if !is_version_named_instance(version) {
                        return None;
                    }
                    version
                };
                (!version.is_empty()).then(|| version.to_string())
            })
        })
}

fn resolve_game_mc_version(json: &serde_json::Value) -> Option<String> {
    declared_mc_version(json).or_else(|| {
        ["inheritsFrom", "id"].into_iter().find_map(|key| {
            json[key].as_str().filter(|value| !value.trim().is_empty()).map(str::to_string)
        })
    })
}

fn loader_version_from_library(name: &str, marker: &str) -> Option<String> {
    if !name.contains(marker) {
        return None;
    }
    name.split(':').nth(2).map(|version| version.to_string())
}

fn forge_version_from_fmlloader(name: &str) -> Option<String> {
    let version = loader_version_from_library(name, "net.minecraftforge:fmlloader:")?;
    // 新版 Forge 的 fmlloader 版本通常是 mcVersion-forgeVersion，只展示真正的 Forge 版本。
    version
        .rsplit_once('-')
        .map(|(_, forge_version)| forge_version.to_string())
        .or(Some(version))
}

fn collect_argument_values(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => out.push(text.to_string()),
        serde_json::Value::Array(values) => {
            for item in values {
                collect_argument_values(item, out);
            }
        }
        serde_json::Value::Object(object) => {
            if let Some(value) = object.get("value") {
                collect_argument_values(value, out);
            }
        }
        _ => {}
    }
}

fn argument_value_after_flag(
    json: &serde_json::Value,
    section: &str,
    flag: &str,
) -> Option<String> {
    let mut args = Vec::new();
    collect_argument_values(json.get("arguments")?.get(section)?, &mut args);
    args.windows(2).find_map(|pair| {
        let key = pair[0].trim();
        let value = pair[1].trim();
        if key == flag && !value.is_empty() && !value.starts_with("--") {
            Some(value.to_string())
        } else {
            None
        }
    })
}

fn has_loader_metadata_type(json: &serde_json::Value, expected_type: &str) -> bool {
    json.get("loader")
        .and_then(|loader| loader.get("type"))
        .and_then(|value| value.as_str())
        .is_some_and(|loader_type| loader_type.eq_ignore_ascii_case(expected_type))
}

fn loader_metadata_version(json: &serde_json::Value, expected_type: &str) -> Option<String> {
    if !has_loader_metadata_type(json, expected_type) {
        return None;
    }
    json.get("loader")?
        .get("version")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn has_neoforge_library(json: &serde_json::Value) -> bool {
    json.get("libraries")
        .and_then(|v| v.as_array())
        .is_some_and(|libraries| {
            libraries.iter().any(|lib| {
                lib.get("name")
                    .and_then(|v| v.as_str())
                    .is_some_and(|name| name.contains("net.neoforged"))
            })
        })
}

fn has_neoforge_runtime_marker(json: &serde_json::Value, main_class: &str) -> bool {
    if main_class.starts_with("net.neoforged.") {
        return true;
    }
    json.get("libraries")
        .and_then(|v| v.as_array())
        .is_some_and(|libraries| {
            libraries.iter().any(|lib| {
                lib.get("name")
                    .and_then(|v| v.as_str())
                    .is_some_and(|name| {
                        // 共享依赖也可能来自 NeoForged，只有加载器运行库能覆盖 Forge 参数。
                        name.starts_with("net.neoforged:fmlloader:")
                            || name.starts_with("net.neoforged.fancymodloader:loader:")
                    })
            })
        })
}

fn has_argument_value(json: &serde_json::Value, section: &str, expected: &str) -> bool {
    let Some(arguments) = json.get("arguments").and_then(|v| v.get(section)) else {
        return false;
    };
    let mut values = Vec::new();
    collect_argument_values(arguments, &mut values);
    values.iter().any(|value| value == expected)
}

fn has_forge_runtime_marker(json: &serde_json::Value, main_class: &str) -> bool {
    if main_class.contains("cpw.mods.bootstraplauncher")
        && has_argument_value(json, "game", "forgeclient")
    {
        return true;
    }
    json.get("libraries")
        .and_then(|v| v.as_array())
        .is_some_and(|libraries| {
            libraries.iter().any(|lib| {
                lib.get("name")
                    .and_then(|v| v.as_str())
                    .is_some_and(|name| {
                        name.starts_with("net.minecraftforge:fmlloader:")
                            || name.starts_with("net.minecraftforge:fmlearlydisplay:")
                    })
            })
        })
}

pub fn detect_loader(json: &serde_json::Value, _version_name: &str) -> (String, String) {
    if let Some(version) = loader_metadata_version(json, "neoforge") {
        return ("neoforge".to_string(), version);
    }

    if let Some(version) = argument_value_after_flag(json, "game", "--fml.neoForgeVersion") {
        return ("neoforge".to_string(), version);
    }
    // Legacy NeoForge 复用 forgeVersion 参数；先取自己的 Maven 坐标，保留含 MC 前缀的完整版本。
    if let Some(libraries) = json.get("libraries").and_then(|v| v.as_array()) {
        for lib in libraries {
            let name = lib.get("name").and_then(|v| v.as_str()).unwrap_or("");
            for marker in ["net.neoforged:neoforge:", "net.neoforged:forge:"] {
                if name.starts_with(marker) {
                    if let Some(version) = loader_version_from_library(name, marker) {
                        return ("neoforge".to_string(), version);
                    }
                }
            }
        }
    }
    let main_class = json.get("mainClass").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(version) = argument_value_after_flag(json, "game", "--fml.forgeVersion") {
        let loader = if has_neoforge_runtime_marker(json, main_class) {
            "neoforge"
        } else {
            "forge"
        };
        return (loader.to_string(), version);
    }

    if let Some(libraries) = json.get("libraries").and_then(|v| v.as_array()) {
        for lib in libraries {
            let name = lib.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(version) = loader_version_from_library(name, "net.fabricmc:fabric-loader:")
            {
                return ("fabric".to_string(), version);
            }
            if let Some(version) = loader_version_from_library(name, "org.quiltmc:quilt-loader:") {
                return ("quilt".to_string(), version);
            }
            if let Some(version) = loader_version_from_library(name, "net.minecraftforge:forge:") {
                return ("forge".to_string(), version);
            }
            if let Some(version) =
                loader_version_from_library(name, "net.minecraftforge:minecraftforge:")
            {
                return ("forge".to_string(), version);
            }
            if let Some(version) = forge_version_from_fmlloader(name) {
                return ("forge".to_string(), version);
            }
        }
    }

    if main_class.contains("net.neoforged") || has_neoforge_library(json) {
        // 新版 NeoForge 不一定保留 net.neoforged:neoforge 主库，需用启动参数和库前缀兜底识别。
        return ("neoforge".to_string(), String::new());
    }
    if has_loader_metadata_type(json, "neoforge") {
        return ("neoforge".to_string(), String::new());
    }

    if json
        .get("minecraftArguments")
        .and_then(|v| v.as_str())
        .is_some_and(|args| args.contains("FMLTweaker"))
    {
        return ("forge".to_string(), String::new());
    }
    if has_forge_runtime_marker(json, main_class) {
        return ("forge".to_string(), String::new());
    }

    ("vanilla".to_string(), String::new())
}

pub fn remove_empty_legacy_arguments(json: &mut serde_json::Value) {
    if json
        .get("minecraftArguments")
        .and_then(|v| v.as_str())
        .is_none()
    {
        return;
    }
    let remove_arguments = json.get("arguments").is_some_and(|arguments| {
        ["jvm", "game"].iter().all(|key| {
            arguments
                .get(key)
                .and_then(|value| value.as_array())
                .map(|values| values.is_empty())
                .unwrap_or(true)
        })
    });
    if remove_arguments {
        if let Some(object) = json.as_object_mut() {
            object.remove("arguments");
        }
    }
}

pub fn strip_launcher_private_version_fields(json: &mut serde_json::Value) {
    if let Some(object) = json.as_object_mut() {
        object.remove("name");
        object.remove("mcVersion");
        object.remove("loader");
    }
    remove_empty_legacy_arguments(json);
}

const INSTANCE_INSTALL_MARKER: &str = ".oaoi_installing";
const INSTANCE_INSTALL_MARKER_LIMIT: u64 = 4096;
const INSTANCE_SHARED_LOCK_MARKER: &str = "lock=instance-shared-v1";

pub(crate) fn instance_install_marker(details: &str) -> String {
    // 原版与整合包安装在实例锁内写标记。共享盘上这把锁优先于当前机器的 PID。
    format!(
        "pid={}\n{details}\n{INSTANCE_SHARED_LOCK_MARKER}\n",
        std::process::id()
    )
}

pub(crate) fn create_pending_instance_directory(
    path: &Path,
    marker_contents: &str,
    cancel_name: Option<&str>,
) -> std::io::Result<()> {
    use std::io::{self, Write};

    if marker_contents.len() as u64 > INSTANCE_INSTALL_MARKER_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "实例安装标记超出大小限制",
        ));
    }
    ensure_no_redirect_components(path).map_err(io::Error::other)?;
    match std::fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "实例目录已存在",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let game_root = path
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "实例目录缺少游戏根目录"))?;
    let staging_root = game_root.join("launcher-data").join("instance-staging");
    ensure_no_redirect_components(&staging_root).map_err(io::Error::other)?;
    std::fs::create_dir_all(&staging_root)?;
    ensure_no_redirect_components(&staging_root).map_err(io::Error::other)?;
    let staged = staging_root.join(format!("{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&staged)?;
    let marker = staged.join(INSTANCE_INSTALL_MARKER);
    let result = (|| {
        ensure_no_redirect_components(&marker).map_err(io::Error::other)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)?;
        file.write_all(marker_contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        ensure_no_redirect_components(path).map_err(io::Error::other)?;
        let pending = cancel_name
            .map(|name| -> io::Result<_> {
                let instance_key = normalized_path_task_key(path);
                let mut tasks = install_cancel()
                    .lock()
                    .map_err(|_| io::Error::other("安装任务状态锁已损坏"))?;
                let task = tasks
                    .get_mut(name)
                    .ok_or_else(|| io::Error::other("安装任务已结束"))?;
                if task.flag.load(Ordering::Relaxed) {
                    return Err(io::Error::other("用户取消安装"));
                }
                // 先登记关联，再在全局锁外发布。其他安装可在远端改名尚未返回时取消。
                task.pending_instance = Some(instance_key.clone());
                Ok((name, instance_key, task.flag.clone()))
            })
            .transpose()?;
        #[cfg(test)]
        install_task_test_checkpoint("before-instance-publish");
        // 先同步标记再发布目录，进程被中断时正式名称不会被空目录占住。
        #[cfg(windows)]
        let published = crate::windows_paths::move_path_to_vacant_name(&staged, path);
        #[cfg(not(windows))]
        let published = std::fs::rename(&staged, path);

        if let Err(error) = published {
            if let Some((name, instance_key, flag)) = pending {
                let mut tasks = install_cancel()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if let Some(task) = tasks.get_mut(name).filter(|task| {
                    Arc::ptr_eq(&task.flag, &flag)
                        && task.pending_instance.as_deref() == Some(instance_key.as_str())
                }) {
                    task.pending_instance = None;
                }
            }
            return Err(if std::fs::symlink_metadata(path).is_ok() {
                io::Error::new(io::ErrorKind::AlreadyExists, "实例目录已存在")
            } else {
                error
            });
        }
        Ok(())
    })();
    if result.is_err() && ensure_no_redirect_components(&staged).is_ok() {
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_dir(&staged);
    }
    result
}

#[derive(serde::Deserialize, Serialize)]
struct InstanceInstallCommit {
    schema: u32,
    pid: u32,
    name: String,
    version_sha256: String,
    #[serde(default)]
    shared_lock: bool,
}

struct InstanceInstallMarker {
    contents: String,
    modified: std::time::SystemTime,
}

impl InstanceInstallMarker {
    fn commit(&self) -> Option<InstanceInstallCommit> {
        serde_json::from_str::<InstanceInstallCommit>(&self.contents)
            .ok()
            .filter(|marker| marker.schema == 1 && marker.pid != 0)
    }

    fn owner(&self) -> Option<u32> {
        self.commit().map(|commit| commit.pid).or_else(|| {
            self.contents
                .lines()
                .next()?
                .strip_prefix("pid=")?
                .parse()
                .ok()
                .filter(|pid| *pid != 0)
        })
    }

    fn uses_shared_lock(&self) -> bool {
        self.commit().is_some_and(|commit| commit.shared_lock)
            || self
                .contents
                .lines()
                .any(|line| line == INSTANCE_SHARED_LOCK_MARKER)
    }

    fn owner_is_running(&self, dir: &Path) -> Result<bool, String> {
        #[cfg(windows)]
        if let Some(pid) = self.local_owner(dir).filter(|pid| *pid != std::process::id()) {
            return crate::launch::install_marker_owner_running(pid, self.modified);
        }
        #[cfg(not(windows))]
        let _ = dir;
        Ok(false)
    }

    #[cfg(windows)]
    fn local_owner(&self, dir: &Path) -> Option<u32> {
        // 新标记在服务器本机盘符和远程别名下都只信共享锁。旧本地记录仍可核验 PID。
        if self.uses_shared_lock() || windows_install_path_is_remote(dir) {
            None
        } else {
            self.owner()
        }
    }

    fn can_complete(&self, dir: &Path, name: &str) -> Result<bool, String> {
        use sha2::{Digest, Sha256};
        let Some(commit) = self.commit().filter(|commit| commit.name == name) else {
            return Ok(false);
        };
        let json_path = version_json_path(dir, name);
        let jar_path = version_jar_path(dir, name);
        ensure_no_redirect_components(&json_path)?;
        ensure_no_redirect_components(&jar_path)?;
        if !json_path.is_file() || !jar_path.is_file() {
            return Ok(false);
        }
        let config = read_bounded_game_json(&json_path, MAX_VERSION_JSON_BYTES)
            .map_err(|error| format!("读取版本配置失败: {error}"))?;
        if format!("{:x}", Sha256::digest(&config)) != commit.version_sha256 {
            return Ok(false);
        }
        let config: serde_json::Value = serde_json::from_slice(&config)
            .map_err(|error| format!("解析版本配置失败: {error}"))?;
        let jar_size = std::fs::metadata(&jar_path)
            .map_err(|error| format!("检查版本 JAR 失败: {error}"))?
            .len();
        if jar_size == 0
            || config["mainClass"].as_str().is_none_or(str::is_empty)
            || config["downloads"]["client"]["size"]
                .as_u64()
                .is_some_and(|size| size != jar_size)
        {
            return Ok(false);
        }
        if let Some(expected) = config["downloads"]["client"]["sha1"].as_str().map(str::trim).filter(|value| !value.is_empty()) {
            return crate::downloader::fs::hash_file_sha1(&jar_path)
                .map(|actual| actual.eq_ignore_ascii_case(expected));
        }
        // 部分旧清单只提供大小，恢复发布前仍须核对每个 JAR 条目的 CRC。
        Ok(crate::downloader::fs::verify_jar_integrity(&jar_path, None).is_ok())
    }
}

#[cfg(windows)]
fn windows_install_path_is_remote(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    let lexical = lexical_task_path(path);
    let Some(Component::Prefix(prefix)) = lexical.components().next() else {
        return false;
    };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
            const DRIVE_REMOTE: u32 = 4;
            (unsafe { GetDriveTypeW(root.as_ptr()) }) == DRIVE_REMOTE
        }
        _ => false,
    }
}

fn read_instance_install_marker(dir: &Path) -> Result<Option<InstanceInstallMarker>, String> {
    use std::io::Read;

    let path = dir.join(INSTANCE_INSTALL_MARKER);
    ensure_no_redirect_components(&path)?;
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Err("实例安装标记不是普通文件".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("检查实例安装标记失败: {error}")),
    };
    let modified = meta
        .modified()
        .map_err(|error| format!("读取安装标记时间失败: {error}"))?;
    let file = std::fs::File::open(&path).map_err(|error| format!("打开安装标记失败: {error}"))?;
    let mut contents = Vec::new();
    file.take(INSTANCE_INSTALL_MARKER_LIMIT + 1)
        .read_to_end(&mut contents)
        .map_err(|error| format!("读取安装标记失败: {error}"))?;
    if contents.len() as u64 > INSTANCE_INSTALL_MARKER_LIMIT {
        return Err("实例安装标记超出大小限制".to_string());
    }
    Ok(Some(InstanceInstallMarker {
        contents: String::from_utf8_lossy(&contents).into_owned(),
        modified,
    }))
}

fn interrupted_install_attempt(dir: &Path) -> Result<Option<(InstanceInstallMarker, String)>, String> {
    use sha2::{Digest, Sha256};
    let path = dir.join(INSTANCE_INSTALL_MARKER);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err("实例安装标记不是普通文件".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("检查实例安装标记失败: {error}")),
    }
    let changed = "安装记录已变化，请刷新中断安装列表";
    let directory = crate::mod_update::instance_directory_token(dir)?.ok_or(changed)?;
    let entry = crate::mod_update::regular_file_token(&path)?.ok_or(changed)?;
    let marker = read_instance_install_marker(dir)?.ok_or(changed)?;
    // 同名目录重建、标记被替换或原地改写，都代表需要用户重新确认的安装记录。
    crate::mod_update::require_instance_directory_token(dir, &directory)?;
    if crate::mod_update::regular_file_token(&path)?.as_deref() != Some(entry.as_str()) {
        return Err(changed.into());
    }
    let mut digest = Sha256::new();
    digest.update(directory.as_bytes());
    digest.update([0]);
    digest.update(entry.as_bytes());
    digest.update([0]);
    digest.update(marker.contents.as_bytes());
    Ok(Some((marker, format!("{:x}", digest.finalize()))))
}

pub(crate) fn commit_instance_install_version(
    dir: &Path,
    name: &str,
    version: &serde_json::Value,
) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::io::Write;

    let name = safe_path_name(name, "版本名")?;
    let marker = read_instance_install_marker(dir)?.ok_or("实例安装标记不存在")?;
    let pid = std::process::id();
    if marker.owner() != Some(pid) {
        return Err("当前任务不拥有实例安装标记".to_string());
    }
    let config = serde_json::to_vec_pretty(version)
        .map_err(|error| format!("序列化版本配置失败: {error}"))?;
    let commit = InstanceInstallCommit {
        schema: 1,
        pid,
        name: name.clone(),
        version_sha256: format!("{:x}", Sha256::digest(config)),
        shared_lock: marker.uses_shared_lock(),
    };
    let marker_path = dir.join(INSTANCE_INSTALL_MARKER);
    let temporary = dir.join(format!(
        ".oaoi-install-commit-{:032x}.tmp",
        rand::random::<u128>()
    ));
    ensure_no_redirect_components(&temporary)?;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)
        .map_err(|error| format!("创建临时安装标记失败: {error}"))?;
    let result = serde_json::to_writer(&mut file, &commit)
        .map_err(|error| format!("写入安装提交标记失败: {error}"))
        .and_then(|()| {
            file.flush()
                .and_then(|()| file.sync_all())
                .map_err(|error| format!("同步安装提交标记失败: {error}"))
        });
    drop(file);
    let result = result.and_then(|()| {
        crate::downloader::fs::replace_file_atomically(&temporary, &marker_path)
            .map_err(|error| format!("发布安装提交标记失败: {error}"))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result?;
    // 提交标记先落盘。只有完整配置与预期摘要一致时，异常退出后才允许补发实例。
    crate::installer::write_version_json_atomic(&version_json_path(dir, &name), version)
}

#[derive(Serialize)]
pub struct InterruptedInstance {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none", rename = "installAttempt")]
    install_attempt: Option<String>,
    can_complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic: Option<String>,
}

#[tauri::command]
pub async fn list_interrupted_instances(
    game_dir: String,
) -> Result<Vec<InterruptedInstance>, String> {
    tokio::task::spawn_blocking(move || list_interrupted_instances_blocking(&game_dir))
        .await
        .map_err(|error| format!("读取中断安装任务失败: {error}"))?
}

fn list_interrupted_instances_blocking(game_dir: &str) -> Result<Vec<InterruptedInstance>, String> {
    let versions = versions_dir(&resolve_game_dir(game_dir));
    ensure_no_redirect_components(&versions)?;
    let entries = match std::fs::read_dir(&versions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("读取版本目录失败: {error}")),
    };
    let mut interrupted = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if safe_path_name(&name, "版本名").is_err()
            || !dir.is_dir()
            || ensure_no_redirect_components(&dir).is_err()
        {
            continue;
        }
        if matches!(instance_has_install_marker(&dir), Ok(false)) {
            continue;
        }
        let lock_diagnostic = match crate::mod_manager::mod_mutation_lock(game_dir, &name)
            .and_then(|lock| lock.is_busy())
        {
            Ok(true) => continue,
            Ok(false) => None,
            Err(error) => Some(error),
        };
        let (marker, install_attempt) = match interrupted_install_attempt(&dir) {
            Ok(Some(attempt)) => attempt,
            Ok(None) => continue,
            Err(error) => {
                // 标记无法读取时，仍显示实例，但不允许直接继续提交或移出。
                interrupted.push(InterruptedInstance {
                    name,
                    install_attempt: None,
                    can_complete: false,
                    diagnostic: Some(error),
                });
                continue;
            }
        };
        if marker.owner() == Some(std::process::id()) {
            let instance_key = normalized_path_task_key(&dir);
            let tasks = install_cancel()
                .lock()
                .map_err(|_| "安装任务状态锁已损坏")?;
            if tasks
                .values()
                .any(|task| task.pending_instance.as_deref() == Some(instance_key.as_str()))
            {
                continue;
            }
        }
        let diagnostic = match marker.owner_is_running(&dir) {
            Ok(true) => continue,
            Ok(false) => lock_diagnostic,
            Err(error) => Some(error),
        };
        interrupted.push(InterruptedInstance {
            install_attempt: diagnostic.is_none().then_some(install_attempt),
            can_complete: diagnostic.is_none() && marker.can_complete(&dir, &name).unwrap_or(false),
            name,
            diagnostic,
        });
    }
    interrupted.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(interrupted)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptedInstallAction {
    Complete,
    Keep,
}

#[derive(Serialize)]
pub struct InterruptedInstallResult {
    completed: bool,
    retained_path: Option<String>,
}

#[tauri::command]
pub async fn recover_interrupted_instance(
    game_dir: String,
    name: String,
    action: InterruptedInstallAction,
    expected_install_attempt: String,
) -> Result<InterruptedInstallResult, String> {
    tokio::task::spawn_blocking(move || {
        recover_interrupted_instance_blocking(&game_dir, &name, action, &expected_install_attempt)
    })
    .await
    .map_err(|error| format!("恢复中断安装任务失败: {error}"))?
}

fn recover_interrupted_instance_blocking(
    game_dir: &str,
    name: &str,
    action: InterruptedInstallAction,
    expected_install_attempt: &str,
) -> Result<InterruptedInstallResult, String> {
    let name = safe_path_name(name, "版本名")?;
    let root = resolve_game_dir(game_dir);
    let dir = version_dir(&root, &name);
    let lock = crate::mod_manager::mod_mutation_lock(game_dir, &name)?;
    let _guard = lock
        .try_lock()
        .map_err(|_| "实例正在处理其他文件任务，请稍后再试")?;
    if crate::launch::is_instance_running(game_dir, &name)? {
        return Err("请先关闭正在运行的实例".to_string());
    }
    let task_key = try_register_delete_task(game_dir, &name)?;
    let result = (|| {
        let current_attempt = || -> Result<InstanceInstallMarker, String> {
            interrupted_install_attempt(&dir)?
                .filter(|(_, token)| token == expected_install_attempt)
                .map(|(marker, _)| marker)
                .ok_or_else(|| "安装记录已变化，请刷新中断安装列表后重试".to_string())
        };
        let marker = current_attempt()?;
        if marker.owner_is_running(&dir)? {
            return Err("该实例仍在安装，请等待任务完成".to_string());
        }
        match action {
            InterruptedInstallAction::Complete => {
                if !marker.can_complete(&dir, &name)? {
                    return Err("安装结果未通过完整性检查，请保留文件后重新安装".to_string());
                }
                current_attempt()?;
                std::fs::remove_file(dir.join(INSTANCE_INSTALL_MARKER))
                    .map_err(|error| format!("发布恢复后的实例失败: {error}"))?;
                Ok(InterruptedInstallResult {
                    completed: true,
                    retained_path: None,
                })
            }
            InterruptedInstallAction::Keep => {
                current_attempt()?;
                let path = retain_interrupted_instance(&root, &dir, &name)?;
                Ok(InterruptedInstallResult {
                    completed: false,
                    retained_path: Some(explorer_path(&path)),
                })
            }
        }
    })();
    unregister_cancel(&task_key);
    result
}

fn retain_interrupted_instance(root: &Path, dir: &Path, name: &str) -> Result<PathBuf, String> {
    retain_instance_directory(root, dir, name, "interrupted-installations")
}

pub(crate) fn retain_instance_directory(
    root: &Path,
    dir: &Path,
    name: &str,
    category: &str,
) -> Result<PathBuf, String> {
    retain_instance_directory_with_state(root, dir, name, category, |_| Ok(()))
}

pub(crate) fn retain_instance_directory_with_state(
    root: &Path,
    dir: &Path,
    name: &str,
    category: &str,
    prepare: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let retained = root.join("launcher-data").join(category);
    ensure_no_redirect_components(dir)?;
    ensure_no_redirect_components(&retained)?;
    std::fs::create_dir_all(&retained).map_err(|error| format!("创建保留目录失败: {error}"))?;
    ensure_no_redirect_components(&retained)?;
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|error| format!("解析路径 {} 失败: {error}", path.display()))
    };
    let source = canonical(dir)?;
    let retained = canonical(&retained)?;
    if source.parent() != Some(canonical(&versions_dir(root))?.as_path())
        || !retained.starts_with(canonical(root)?)
    {
        return Err("实例和保留目录必须位于当前游戏目录内".to_string());
    }
    let container = retained.join(format!("{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&container).map_err(|error| format!("创建独立保留目录失败: {error}"))?;
    if let Err(error) = prepare(&container) {
        let _ = std::fs::remove_dir(&container);
        return Err(error);
    }
    let target = container.join(name);
    #[cfg(windows)]
    let moved = crate::windows_paths::move_path_to_vacant_name(&source, &target);
    #[cfg(not(windows))]
    let moved = std::fs::rename(&source, &target);
    if let Err(error) = moved {
        let _ = std::fs::remove_dir(&container);
        return Err(format!("移动实例失败: {error}"));
    }
    Ok(target)
}

fn instance_has_install_marker(instance_dir: &Path) -> Result<bool, String> {
    let marker = instance_dir.join(INSTANCE_INSTALL_MARKER);
    match std::fs::symlink_metadata(&marker) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "检查实例安装状态失败 {}: {}",
            marker.display(),
            error
        )),
    }
}

pub(crate) fn ensure_instance_published(instance_dir: &Path) -> Result<(), String> {
    ensure_no_redirect_components(instance_dir)?;
    if instance_has_install_marker(instance_dir)? {
        return Err(format!("实例安装尚未完成: {}", instance_dir.display()));
    }
    Ok(())
}

#[tauri::command]
pub async fn instance_name_occupied(game_dir: String, name: String) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || check_instance_name_occupied(&game_dir, &name))
        .await
        .map_err(|error| format!("检查实例名称任务失败: {}", error))?
}

fn check_instance_name_occupied(game_dir: &str, name: &str) -> Result<bool, String> {
    let safe_name = safe_path_name(name, "版本名")?;
    let versions = versions_dir(&resolve_game_dir(game_dir));
    ensure_no_redirect_components(&versions)?;
    match std::fs::symlink_metadata(versions.join(safe_name)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("检查实例名称失败: {}", error)),
    }
}

#[tauri::command]
pub async fn list_installed_versions(
    game_dir: String,
    include_damaged: Option<bool>,
    version_name: Option<String>,
) -> Result<Vec<InstanceInfo>, String> {
    tokio::task::spawn_blocking(move || {
        list_installed_versions_blocking(
            &game_dir,
            include_damaged.unwrap_or(false),
            version_name.as_deref(),
        )
    })
    .await
    .map_err(|error| format!("读取版本列表的任务失败: {}", error))?
}

fn read_installed_version_config(path: &Path) -> Result<Option<serde_json::Value>, String> {
    ensure_no_redirect_components(path)?;
    let data = match read_bounded_game_json(path, MAX_VERSION_JSON_BYTES) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取版本配置失败 {}: {}", path.display(), error)),
    };
    let json: serde_json::Value = serde_json::from_slice(&data)
        .map_err(|error| format!("解析版本配置失败 {}: {}", path.display(), error))?;
    if !json.is_object() {
        return Err(format!("版本配置必须是 JSON 对象: {}", path.display()));
    }
    Ok(Some(json))
}

fn has_instance_payload(dir: &Path, name: &str) -> bool {
    // 没有配置的普通缓存目录不列为实例，只识别残留客户端或实例数据目录。
    std::fs::symlink_metadata(version_jar_path(dir, name))
        .is_ok_and(|meta| meta.is_file() && !is_windows_reparse_point(&meta))
        || ["saves", "mods", "resourcepacks", "shaderpacks"]
            .iter()
            .any(|folder| {
                std::fs::symlink_metadata(dir.join(folder)).is_ok_and(|meta| {
                    meta.is_dir()
                        && !meta.file_type().is_symlink()
                        && !is_windows_reparse_point(&meta)
                })
            })
}

fn list_installed_versions_blocking(
    game_dir: &str,
    include_damaged: bool,
    version_name: Option<&str>,
) -> Result<Vec<InstanceInfo>, String> {
    let dir = resolve_game_dir(game_dir);
    let versions_path = versions_dir(&dir);
    ensure_no_redirect_components(&versions_path)?;
    if !versions_path.exists() {
        return Ok(vec![]);
    }
    let mut list = Vec::new();
    let mut diagnostics = Vec::new();
    let version_filter = version_name.map(std::ffi::OsStr::new);
    let entries = std::fs::read_dir(&versions_path)
        .map_err(|error| format!("读取版本目录失败 {}: {}", versions_path.display(), error))?;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                diagnostics.push(format!("读取版本目录项失败: {}", error));
                continue;
            }
        };
        // 启动入口只检查所选目录的身份和配置，避免读取无关实例或统计它们的 Mod。
        let file_name = entry.file_name();
        if version_filter.is_some_and(|name| file_name.as_os_str() != name) {
            continue;
        }
        let path = entry.path();
        if let Err(error) = ensure_no_redirect_components(&path) {
            diagnostics.push(format!("跳过不安全版本目录 {}: {}", path.display(), error));
            continue;
        }
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => {}
            Ok(_) => continue,
            Err(error) => {
                diagnostics.push(format!(
                    "读取版本目录类型失败 {}: {}",
                    path.display(),
                    error
                ));
                continue;
            }
        }
        // 界面卡片记录读取配置时的目录身份，以后提交操作仍对应这一代实例。
        let instance_identity = crate::mod_update::instance_directory_token(&path)
            .unwrap_or_else(|error| {
                diagnostics.push(error);
                None
            });
        let still_current = || {
            instance_identity.as_ref().is_none_or(|expected| {
                crate::mod_update::instance_directory_token(&path)
                    .is_ok_and(|current| current.as_ref() == Some(expected))
            })
        };
        match instance_has_install_marker(&path) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                diagnostics.push(error);
                continue;
            }
        }
        let name = file_name.to_string_lossy().into_owned();
        let json_path = version_json_path(&path, &name);
        let config = match read_installed_version_config(&json_path) {
            Ok(None) if include_damaged && has_instance_payload(&path, &name) => Err(format!(
                "实例仍有文件，缺少版本配置 {}",
                explorer_path(&json_path)
            )),
            result => result,
        };
        let raw_json = match config {
            Ok(Some(json)) => json,
            Ok(None) => continue,
            Err(message) => {
                if include_damaged && still_current() {
                    list.push(InstanceInfo {
                        name,
                        instance_identity,
                        config_issue: Some(InstanceConfigIssue {
                            path: explorer_path(&json_path),
                            message: message.clone(),
                        }),
                        ..InstanceInfo::default()
                    });
                }
                diagnostics.push(message);
                continue;
            }
        };
        let (json, config_issue) = match load_merged_version_json(&dir, &name) {
            Ok(merged) => {
                // 主类可来自父配置，只有完整合并后才能判断该实例是否可启动。
                let issue = include_damaged
                    .then(|| version_main_class(&merged.json).err())
                    .flatten()
                    .map(|message| InstanceConfigIssue {
                        path: explorer_path(&json_path),
                        message,
                    });
                (merged.json, issue)
            }
            Err(error) => {
                let path = explorer_path(&json_path);
                let message = format!("合并版本配置失败 {path}: {error}");
                diagnostics.push(message.clone());
                (
                    raw_json,
                    include_damaged.then_some(InstanceConfigIssue { path, message }),
                )
            }
        };
        let mc_version = infer_mc_version(&json);
        let (loader_type, loader_version) = detect_loader(&json, &name);
        let recommended_memory = json["recommendedMemory"].as_u64().map(|v| v as u32);
        let mod_count = match count_instance_mods(&path) {
            Ok(count) => count,
            Err(error) => {
                diagnostics.push(format!("统计版本 {} 的 Mod 失败: {}", name, error));
                0
            }
        };
        let estimated_memory = Some(estimate_memory_by_mod_count(mod_count));
        let pack_recommended_memory = json["packRecommendedMemory"].as_u64().map(|v| v as u32);
        let memory_source = if pack_recommended_memory.is_some() {
            Some("pack".to_string())
        } else {
            Some("mod_count".to_string())
        };
        if !still_current() {
            diagnostics.push(format!("读取期间版本目录已更换: {}", path.display()));
            continue;
        }
        list.push(InstanceInfo {
            name,
            instance_identity,
            mc_version,
            java_major: version_java_major(&json),
            loader_type,
            loader_version,
            recommended_memory,
            pack_recommended_memory,
            estimated_memory,
            memory_source,
            mod_count,
            config_issue,
        });
    }
    if !diagnostics.is_empty() {
        let message = diagnostics.join("; ");
        eprintln!("[instance] 版本列表存在读取错误: {}", message);
        if list.is_empty() {
            return Err(format!("未能读取任何有效版本: {}", message));
        }
    }
    list.sort_by(|a, b| {
        let a_version_named = is_version_named_instance(&a.name);
        let b_version_named = is_version_named_instance(&b.name);
        a_version_named
            .cmp(&b_version_named)
            .then_with(|| {
                if a_version_named && b_version_named {
                    compare_mc_versions(&a.mc_version, &b.mc_version)
                } else {
                    a.name.to_lowercase().cmp(&b.name.to_lowercase())
                }
            })
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(list)
}

fn check_version_deletion_dependencies(game_dir: &Path, name: &str) -> Result<(), String> {
    check_version_move_dependencies(game_dir, name, true)
}

fn check_version_move_dependencies(
    game_dir: &Path,
    name: &str,
    require_readable_dependencies: bool,
) -> Result<(), String> {
    let versions_path = versions_dir(game_dir);
    ensure_no_redirect_components(&versions_path)?;
    let entries = std::fs::read_dir(&versions_path)
        .map_err(|error| format!("检查版本依赖失败 {}: {}", versions_path.display(), error))?;
    let target_path = version_dir(game_dir, name);
    ensure_no_redirect_components(&target_path)?;
    let target_path = std::fs::canonicalize(&target_path).map_err(|error| {
        format!(
            "解析待删除版本目录失败 {}: {}",
            target_path.display(),
            error
        )
    })?;
    let mut dependents = Vec::new();
    let mut diagnostics = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("检查版本依赖时读取目录项失败: {}", error))?;
        let path = entry.path();
        let other_name = entry.file_name().to_string_lossy().to_string();
        if let Err(error) = ensure_no_redirect_components(&path) {
            diagnostics.push(format!("跳过不安全版本目录 {}: {}", path.display(), error));
            continue;
        }
        let metadata = std::fs::metadata(&path)
            .map_err(|error| format!("检查版本依赖失败 {}: {}", path.display(), error))?;
        if !metadata.is_dir() {
            continue;
        }
        // Unicode 小写相同不代表 Windows 上是同一目录，例如 K 与 K 可以共存。
        let resolved_path = std::fs::canonicalize(&path)
            .map_err(|error| format!("解析版本目录失败 {}: {}", path.display(), error))?;
        if resolved_path == target_path {
            continue;
        }
        let json_path = version_json_path(&path, &other_name);
        let json = match read_installed_version_config(&json_path) {
            Ok(Some(json)) => json,
            Ok(None) => continue,
            Err(message) => {
                diagnostics.push(message);
                continue;
            }
        };
        // 读取原始直接引用；合并后的配置会移除继承字段，且无法可靠检查损坏的继承链。
        for field in ["inheritsFrom", "jar"] {
            let Some(reference) = json
                .get(field)
                .and_then(|value| value.as_str())
                .and_then(|value| safe_path_name(value, "依赖版本名").ok())
            else {
                continue;
            };
            let reference_path = version_dir(game_dir, &reference);
            if let Err(error) = ensure_no_redirect_components(&reference_path) {
                diagnostics.push(format!(
                    "版本 {} 的 {} 引用不安全: {}",
                    other_name, field, error
                ));
                continue;
            }
            // 由文件系统解析引用的大小写别名。
            match std::fs::canonicalize(&reference_path) {
                Ok(resolved) if resolved == target_path => {
                    dependents.push(other_name.clone());
                    break;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => diagnostics.push(format!(
                    "解析版本 {} 的 {} 引用失败 {}: {}",
                    other_name,
                    field,
                    reference_path.display(),
                    error
                )),
            }
        }
    }
    let mut blockers = Vec::new();
    if !dependents.is_empty() {
        dependents.sort();
        blockers.push(format!(
            "版本 {} 被以下实例依赖，不能移出: {}",
            name,
            dependents.join("、")
        ));
    }
    if require_readable_dependencies && !diagnostics.is_empty() {
        diagnostics.sort();
        blockers.push(format!(
            "无法确认版本依赖，暂时不能删除；请先修复或清理以下版本配置: {}",
            diagnostics.join("; ")
        ));
    }
    if blockers.is_empty() {
        Ok(())
    } else {
        Err(blockers.join("\n"))
    }
}

#[derive(Serialize, Debug)]
pub struct DeleteVersionResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_path: Option<String>,
}

#[tauri::command]
pub async fn delete_version(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
) -> Result<DeleteVersionResult, String> {
    tokio::task::spawn_blocking(move || {
        let dir = resolve_game_dir(&game_dir);
        let safe_name = safe_path_name(&name, "版本名")?;
        ensure_no_redirect_components(&versions_dir(&dir))?;
        let mutation_lock = crate::mod_manager::mod_mutation_lock(&game_dir, &safe_name)?;
        let _mutation_guard = match mutation_lock.try_lock() {
            Ok(guard) => guard,
            Err(crate::transaction_lock::LockError::Busy) => {
                return Err(format!("版本 {} 正在执行相关文件任务，暂时不能删除", name));
            }
            Err(crate::transaction_lock::LockError::Failed(message)) => return Err(message),
        };
        if crate::launch::is_instance_running(&game_dir, &safe_name)? {
            return Err(format!("版本 {} 正在运行，关闭游戏后才能删除", name));
        }
        let inst_path = version_dir(&dir, &safe_name);
        // 旧卡片也不能通过普通删除处理仍在安装或等待恢复的实例。
        ensure_instance_published(&inst_path)?;
        // 确认时以卡片读到的目录身份为准，最终移出目录前还会再次核对。
        crate::mod_update::require_instance_directory_token(
            &inst_path,
            &expected_instance_identity,
        )?;
        let delete_task_key = try_register_delete_task(&game_dir, &safe_name)?;
        let result = check_version_deletion_dependencies(&dir, &safe_name).and_then(|_| {
            crate::mod_update::delete_instance_with_mod_update_state(
                &dir,
                &safe_name,
                &expected_instance_identity,
            )
        });
        unregister_cancel(&delete_task_key);
        result
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
pub struct IsolatedInstanceResult {
    retained_path: String,
    state_warning: Option<String>,
}

#[tauri::command]
pub async fn isolate_damaged_instance(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
) -> Result<IsolatedInstanceResult, String> {
    tokio::task::spawn_blocking(move || {
        isolate_damaged_instance_blocking(&game_dir, &name, &expected_instance_identity)
    })
    .await
    .map_err(|error| format!("隔离损坏实例任务失败：{error}"))?
}

fn isolate_damaged_instance_blocking(
    game_dir: &str,
    name: &str,
    expected_instance_identity: &str,
) -> Result<IsolatedInstanceResult, String> {
    let root = resolve_game_dir(game_dir);
    let name = safe_path_name(name, "版本名")?;
    let mutation_lock = crate::mod_manager::mod_mutation_lock(game_dir, &name)?;
    let _guard = mutation_lock.try_lock().map_err(|error| match error {
        crate::transaction_lock::LockError::Busy => "实例正在处理文件任务，请稍后重试".to_string(),
        crate::transaction_lock::LockError::Failed(message) => message,
    })?;
    if crate::launch::is_instance_running(game_dir, &name)? {
        return Err("请先关闭正在运行的实例".to_string());
    }
    let path = version_dir(&root, &name);
    ensure_instance_published(&path)?;
    crate::mod_update::require_instance_directory_token(&path, expected_instance_identity)?;
    let config = version_json_path(&path, &name);
    let damaged = match read_installed_version_config(&config) {
        Ok(None) => has_instance_payload(&path, &name),
        Ok(Some(_)) => load_merged_version_json(&root, &name)
            .and_then(|runtime| version_main_class(&runtime.json).map(|_| ()))
            .is_err(),
        Err(_) => true,
    };
    if !damaged {
        return Err("实例配置已可读取，请刷新实例列表".to_string());
    }
    let task_key = try_register_delete_task(game_dir, &name)?;
    // 隔离保留整个目录。已确认有实例引用时仍禁止移出。
    let result = check_version_move_dependencies(&root, &name, false).and_then(|_| {
        crate::mod_update::isolate_instance_with_mod_update_state(&root, &name, expected_instance_identity)
    });
    unregister_cancel(&task_key);
    let (path, state_warning) = result?;
    Ok(IsolatedInstanceResult {
        retained_path: explorer_path(&path),
        state_warning,
    })
}

pub(crate) fn explorer_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    // 扩展 UNC 路径必须恢复网络共享前缀，不能变成相对路径 UNC\server\share。
    if let Some(unc) = value.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", unc)
    } else {
        value.strip_prefix(r"\\?\").unwrap_or(&value).to_string()
    }
}

#[tauri::command]
pub async fn open_folder(
    game_dir: String,
    name: String,
    sub_dir: String,
    allow_interrupted: Option<bool>,
    expected_instance_identity: Option<String>,
) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let path = if allow_interrupted == Some(true) && sub_dir.is_empty() {
            prepare_interrupted_instance_folder(&game_dir, &name)?
        } else {
            prepare_instance_folder(&game_dir, &name, &sub_dir, expected_instance_identity.as_deref())?
        };
        let path_str = explorer_path(&path);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            std::process::Command::new("explorer")
                .arg(&path_str)
                .creation_flags(0x08000000)
                .spawn()
                .map_err(|error| format!("打开目录失败: {}", error))?;
        }
        Ok(path_str)
    })
    .await
    .map_err(|error| format!("打开目录任务失败: {}", error))?
}

fn prepare_interrupted_instance_folder(game_dir: &str, name: &str) -> Result<PathBuf, String> {
    let safe_name = safe_path_name(name, "版本名")?;
    let dir = version_dir(&resolve_game_dir(game_dir), &safe_name);
    ensure_no_redirect_components(&dir)?;
    // 这里只打开实例根目录，不读取或跟随损坏的标记。
    if !dir.is_dir() || !instance_has_install_marker(&dir)? {
        return Err("该实例没有中断的安装".to_string());
    }
    dir.canonicalize()
        .map_err(|error| format!("解析中断安装目录失败: {error}"))
}

fn prepare_instance_folder(
    game_dir: &str,
    name: &str,
    sub_dir: &str,
    expected_instance_identity: Option<&str>,
) -> Result<PathBuf, String> {
    let dir = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let safe_sub = match sub_dir {
        "" => "",
        "mods" => "mods",
        "saves" => "saves",
        "resourcepacks" => "resourcepacks",
        "shaderpacks" => "shaderpacks",
        "config" => "config",
        _ => return Err(format!("非法目录: {}", sub_dir)),
    };
    let mutation_lock = crate::mod_manager::mod_mutation_lock(game_dir, &safe_name)?;
    let _guard = mutation_lock.lock().map_err(|_| "版本文件事务锁已损坏")?;
    let root = version_dir(&dir, &safe_name);
    ensure_instance_published(&root)?;
    // 持有实例身份句柄直到路径检查和创建结束，旧卡片不能操作重建的同名实例。
    let _directory = match expected_instance_identity {
        Some(expected) => Some(crate::mod_update::hold_instance_directory(&root, expected)?),
        None if safe_sub.is_empty() => None,
        None => return Err("无法确认实例目录身份，请刷新实例列表后重试".to_string()),
    };
    let config = version_json_path(&root, &safe_name);
    if safe_sub.is_empty() {
        match std::fs::symlink_metadata(&config) {
            Ok(_) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && has_instance_payload(&root, &safe_name) => {}
            Err(error) => return Err(format!("无法找到实例 {} 的配置：{}", safe_name, error)),
        }
        return root
            .canonicalize()
            .map_err(|error| format!("解析实例目录失败: {}", error));
    }
    ensure_no_redirect_components(&config)?;
    if !config.is_file() {
        return Err(format!("已安装实例 {} 不存在", safe_name));
    }

    let target = root.join(safe_sub);
    ensure_no_redirect_components(&target)?;
    if !target.exists() {
        let _activity = begin_file_task()?;
        // 只创建子目录。删除先完成时，不能重新创建整个实例。
        match std::fs::create_dir(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("创建目录失败: {}", error)),
        }
    }
    ensure_no_redirect_components(&target)?;
    if !target.is_dir() {
        return Err(format!("实例路径不是目录: {}", target.display()));
    }
    target
        .canonicalize()
        .map_err(|error| format!("解析实例目录失败: {}", error))
}
