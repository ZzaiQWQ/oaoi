use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use sysinfo::System;

#[cfg(windows)]
#[path = "java_registry.rs"]
mod registry;

#[cfg(windows)]
#[path = "java_signature.rs"]
mod signature;

#[derive(Serialize, Clone)]
pub struct JavaInfo {
    pub path: String,
    pub version: String,
    pub major: u32,
    pub is_64_bit: bool,
    pub requires_confirmation: bool,
}

#[tauri::command]
pub fn get_system_memory() -> u64 {
    let sys = System::new_with_specifics(
        sysinfo::RefreshKind::nothing().with_memory(sysinfo::MemoryRefreshKind::everything()),
    );
    sys.total_memory() / 1024 / 1024
}

#[tauri::command]
pub async fn find_java(
    game_dir: Option<String>,
    deep_scan: Option<bool>,
    search_id: Option<String>,
) -> Result<Vec<JavaInfo>, String> {
    let search = JavaSearch::register(search_id)?;
    tokio::task::spawn_blocking(move || {
        find_java_blocking(game_dir, deep_scan.unwrap_or(false), &|| {
            search.is_cancelled()
        })
    })
    .await
    .map_err(|e| format!("Java 扫描线程失败: {}", e))?
}

#[derive(Default)]
struct JavaSearches {
    active: HashMap<String, Arc<AtomicBool>>,
    cancelled_before_start: VecDeque<(String, Instant)>,
}

impl JavaSearches {
    fn prune_cancelled(&mut self) {
        self.cancelled_before_start
            .retain(|(_, time)| time.elapsed() < Duration::from_secs(30));
    }
}

fn java_searches() -> &'static Mutex<JavaSearches> {
    static SEARCHES: OnceLock<Mutex<JavaSearches>> = OnceLock::new();
    SEARCHES.get_or_init(Mutex::default)
}

struct JavaSearch {
    id: Option<String>,
    cancelled: Arc<AtomicBool>,
}

impl JavaSearch {
    fn register(id: Option<String>) -> Result<Self, String> {
        let cancelled = Arc::new(AtomicBool::new(false));
        if let Some(id) = &id {
            validate_java_search_id(id)?;
            let mut searches = java_searches()
                .lock()
                .map_err(|_| "Java 查找状态锁异常")?;
            searches.prune_cancelled();
            if searches
                .cancelled_before_start
                .iter()
                .any(|(key, _)| key == id)
            {
                return Err("已取消".to_string());
            }
            if searches.active.contains_key(id) {
                return Err("该 Java 查找已在运行".to_string());
            }
            searches.active.insert(id.clone(), cancelled.clone());
        }
        Ok(Self { id, cancelled })
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

impl Drop for JavaSearch {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            if let Ok(mut searches) = java_searches().lock() {
                searches.active.remove(id);
            }
        }
    }
}

fn validate_java_search_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 128 {
        Err("Java 查找编号无效".to_string())
    } else {
        Ok(())
    }
}

#[tauri::command]
pub fn cancel_find_java(search_id: String) -> Result<(), String> {
    validate_java_search_id(&search_id)?;
    let mut searches = java_searches()
        .lock()
        .map_err(|_| "Java 查找状态锁异常")?;
    searches.prune_cancelled();
    if let Some(cancel) = searches.active.get(&search_id) {
        cancel.store(true, Ordering::Relaxed);
    } else if !searches
        .cancelled_before_start
        .iter()
        .any(|(key, _)| key == &search_id)
    {
        // 记录先于查找请求到达的取消指令。
        if searches.cancelled_before_start.len() >= 64 {
            searches.cancelled_before_start.pop_front();
        }
        searches
            .cancelled_before_start
            .push_back((search_id, Instant::now()));
    }
    Ok(())
}

#[tauri::command]
pub async fn probe_selected_java(path: String) -> Result<JavaInfo, String> {
    tokio::task::spawn_blocking(move || {
        get_java_info(Path::new(path.trim()))
            .ok_or_else(|| "未能确认所选路径是可用的 Java".to_string())
    })
    .await
    .map_err(|error| format!("Java 校验线程失败: {}", error))?
}

#[tauri::command]
pub async fn find_automatic_java(
    game_dir: Option<String>,
    expected_major: u32,
    search_id: Option<String>,
    candidate_paths: Option<Vec<String>>,
    deep_scan: Option<bool>,
) -> Result<Option<JavaInfo>, String> {
    if expected_major == 0 {
        return Err("目标 Java 主版本必须大于 0".to_string());
    }
    let search = JavaSearch::register(search_id)?;
    if deep_scan.unwrap_or(false) {
        // 只有快查缺少合适的 Java 才遍历磁盘。取消或未扫完均不能当作本机没有 Java。
        return tokio::task::spawn_blocking(move || {
            find_local_automatic_java(game_dir.as_deref(), expected_major, &[], true, &|| {
                search.is_cancelled()
            })
        })
        .await
        .map_err(|error| format!("Java 全盘查找线程失败: {error}"))?;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let timeout_error = || "自动查找 Java 超时，请重试".to_string();
    let worker = tokio::task::spawn_blocking(move || {
        let cancelled = || search.is_cancelled() || Instant::now() >= deadline;
        let installed = find_automatic_java_cancelable(game_dir.as_deref(), expected_major, &cancelled);
        let candidate_paths = candidate_paths.as_deref().unwrap_or_default();
        if installed.as_ref().is_ok_and(Option::is_some) || candidate_paths.is_empty() {
            return installed;
        }
        let local = find_local_automatic_java(
            game_dir.as_deref(),
            expected_major,
            candidate_paths,
            false,
            &cancelled,
        )?;
        if local.is_some() {
            return Ok(local);
        }
        installed
    });
    // 文件系统查询可能无法中止，等待方先退出；后台在下一个取消检查处停止。
    let result = tokio::time::timeout_at(deadline.into(), worker)
        .await
        .map_err(|_| timeout_error())?;
    if Instant::now() >= deadline {
        return Err(timeout_error());
    }
    result.map_err(|error| format!("自动查找 Java 线程失败: {error}"))?
}

#[tauri::command]
pub async fn java_path_exists(
    path: String,
    expected_major: Option<u32>,
    require_64_bit: Option<bool>,
) -> bool {
    // Java 进程可能直到超时才退出，探测必须离开窗口线程。
    tokio::task::spawn_blocking(move || {
        get_java_info(Path::new(path.trim())).is_some_and(|info| {
            java_info_matches_requirements(&info, expected_major, require_64_bit.unwrap_or(false))
        })
    })
    .await
    .unwrap_or(false)
}

fn java_info_matches_requirements(
    info: &JavaInfo,
    expected_major: Option<u32>,
    require_64_bit: bool,
) -> bool {
    expected_major.map_or(true, |major| info.major == major) && (!require_64_bit || info.is_64_bit)
}

pub(crate) fn is_automatic_java_candidate(info: &JavaInfo, expected_major: u32) -> bool {
    !info.requires_confirmation && java_info_matches_requirements(info, Some(expected_major), true)
}

pub(crate) fn ensure_managed_java_path_safe(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("受管 Java 必须使用绝对路径".to_string());
    }
    crate::downloader::fs::ensure_managed_path_safe(path)
}

pub(crate) fn managed_java_matches_auto(
    path: &Path,
    expected_major: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    check_java_search_cancelled(cancelled)?;
    ensure_managed_java_path_safe(path)?;
    let info = get_java_info_cancelable(path, cancelled);
    check_java_search_cancelled(cancelled)?;
    Ok(info.is_some_and(|info| is_automatic_java_candidate(&info, expected_major)))
}

pub(crate) fn java_path_matches_requirements_cancelable(
    path: &Path,
    expected_major: u32,
    require_64_bit: bool,
    cancel_name: &str,
) -> Result<bool, String> {
    let cancelled = || crate::instance::is_cancelled(cancel_name);
    check_java_search_cancelled(&cancelled)?;
    let info = get_java_info_cancelable(path, &cancelled);
    check_java_search_cancelled(&cancelled)?;
    Ok(info.is_some_and(|info| {
        java_info_matches_requirements(&info, Some(expected_major), require_64_bit)
    }))
}

pub(crate) fn probe_java_major(path: &Path) -> Option<u32> {
    get_java_info(path)
        .map(|info| info.major)
        .filter(|major| *major > 0)
}

fn find_java_blocking(
    game_dir: Option<String>,
    deep_scan: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<JavaInfo>, String> {
    check_java_search_cancelled(cancelled)?;
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    let managed_key = local_managed_runtime_key(game_dir.as_deref());
    let mut sources =
        |stage| collect_java_search_source(stage, game_dir.as_deref(), None, true, cancelled);
    visit_java_installations(
        AUTOMATIC_SEARCH_STAGES,
        true,
        cancelled,
        &mut sources,
        &mut |path| {
            if let Some(info) = get_discovered_java_info(path, managed_key.as_deref(), cancelled) {
                seen.insert(normalize_key(path));
                results.push(info);
            }
            false
        },
    )?;
    if deep_scan {
        visit_java_installations(
            DEEP_SEARCH_STAGES,
            true,
            cancelled,
            &mut sources,
            &mut |path| {
                if seen.insert(normalize_key(path)) {
                    if let Some(candidate) = unconfirmed_java_candidate(path) {
                        let verified = verify_local_java(
                            path,
                            &candidate,
                            None,
                            managed_key.as_deref(),
                            cancelled,
                        );
                        results.push(verified.unwrap_or(candidate));
                    }
                }
                false
            },
        )?;
    }

    results.sort_by(|a, b| {
        b.major
            .cmp(&a.major)
            .then_with(|| b.is_64_bit.cmp(&a.is_64_bit))
            .then_with(|| a.path.cmp(&b.path))
    });
    check_java_search_cancelled(cancelled)?;
    Ok(results)
}

fn local_managed_runtime_key(game_dir: Option<&str>) -> Option<String> {
    managed_runtime_dir(game_dir)
        .filter(|path| is_local_java_scan_path(path) && ensure_managed_java_path_safe(path).is_ok())
        .as_deref()
        .map(normalize_key)
}

#[cfg(windows)]
fn find_local_automatic_java(
    game_dir: Option<&str>,
    expected_major: u32,
    candidate_paths: &[String],
    deep_scan: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<JavaInfo>, String> {
    let managed_key = local_managed_runtime_key(game_dir);
    let mut seen = HashSet::new();
    let mut matched = None;
    let mut visit = |path: &Path| {
        if cancelled() || !seen.insert(normalize_key(path)) {
            return false;
        }
        if let Some(candidate) = unconfirmed_java_candidate(path) {
            matched = verify_local_java(
                path,
                &candidate,
                Some(expected_major),
                managed_key.as_deref(),
                cancelled,
            );
        }
        matched.is_some()
    };

    // 缓存只提供路径线索。实际版本、位数和运行库签名全部从本机重新获取。
    for path in candidate_paths.iter().take(128).map(Path::new) {
        check_java_search_cancelled(cancelled)?;
        if !path.is_absolute()
            || !path.file_name().and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("java.exe"))
        {
            continue;
        }
        if resolve_local_java_scan_path(path).is_some_and(|path| visit(&path)) {
            check_java_search_cancelled(cancelled)?;
            return Ok(matched);
        }
    }
    if deep_scan {
        visit_java_installations(
            DEEP_SEARCH_STAGES,
            true,
            cancelled,
            &mut |stage| collect_java_search_source(stage, game_dir, None, true, cancelled),
            &mut visit,
        )?;
    }
    check_java_search_cancelled(cancelled)?;
    Ok(matched)
}

#[cfg(not(windows))]
fn find_local_automatic_java(
    _game_dir: Option<&str>,
    _expected_major: u32,
    _candidate_paths: &[String],
    _deep_scan: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<JavaInfo>, String> {
    check_java_search_cancelled(cancelled)?;
    Ok(None)
}

pub(crate) fn find_automatic_java_blocking(
    game_dir: Option<&str>,
    expected_major: u32,
    cancel_name: &str,
) -> Result<Option<JavaInfo>, String> {
    let cancelled = || crate::instance::is_cancelled(cancel_name);
    find_automatic_java_cancelable(game_dir, expected_major, &cancelled)
}

fn find_automatic_java_cancelable(
    game_dir: Option<&str>,
    expected_major: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<JavaInfo>, String> {
    check_java_search_cancelled(cancelled)?;
    let managed_runtime = managed_runtime_dir(game_dir);
    select_automatic_java(
        expected_major,
        cancelled,
        managed_runtime.as_deref(),
        &mut |stage| match stage {
            JavaSearchStage::Environment => Ok(environment_java_dirs()),
            JavaSearchStage::Registry => registry_java_dirs(cancelled),
            JavaSearchStage::ManagedRuntime => {
                managed_runtime_dirs(game_dir, Some(expected_major), true, cancelled)
            }
            JavaSearchStage::Priority | JavaSearchStage::Drives => Ok(Vec::new()),
        },
        &mut |path| get_java_info_cancelable(path, cancelled),
    )
}

fn select_automatic_java(
    expected_major: u32,
    cancelled: &dyn Fn() -> bool,
    managed_runtime: Option<&Path>,
    sources: &mut dyn FnMut(JavaSearchStage) -> Result<Vec<PathBuf>, String>,
    probe: &mut dyn FnMut(&Path) -> Option<JavaInfo>,
) -> Result<Option<JavaInfo>, String> {
    let managed_key = std::cell::OnceCell::new();
    let mut checked_java = HashSet::new();
    let mut managed_probe_error = None;
    for &stage in AUTOMATIC_SEARCH_STAGES {
        check_java_search_cancelled(cancelled)?;
        for dir in sources(stage)? {
            check_java_search_cancelled(cancelled)?;
            // 按需解析候选，避免提前访问其余 PATH 目录。
            if !dir.is_absolute() {
                continue;
            }
            let configured_runtime = stage == JavaSearchStage::ManagedRuntime && managed_runtime.is_some();
            let local_dir = if configured_runtime {
                // 运行库更名替换时 bin 可暂时缺失。先等待安装，再检查实际文件。
                dir.clone()
            } else {
                let Some(path) = resolve_local_java_scan_path(&dir) else {
                    continue;
                };
                path
            };
            let local_path = java_exe_path(&local_dir);
            let shared_java7 = configured_runtime
                && expected_major == 7
                && managed_runtime.is_some_and(|root| dir == root.join("jre-7/bin"))
                && !is_local_java_scan_path(&dir);
            let key = managed_key.get_or_init(|| {
                managed_runtime
                    .and_then(resolve_local_java_scan_path)
                    .as_deref()
                    .map(normalize_key)
            });
            let _managed_guard = if configured_runtime || key
                .as_ref()
                .zip(local_path.ancestors().nth(3))
                .is_some_and(|(managed_key, runtime)| normalize_key(runtime) == *managed_key)
            {
                let wait = if configured_runtime { crate::java_download::JAVA_PROBE_WAIT } else { Duration::ZERO };
                let guard = match lock_discovered_managed_java(&java_exe_path(&dir), wait, cancelled) {
                    Ok(Some(guard)) => guard,
                    Ok(None) => continue,
                    Err(crate::transaction_lock::LockError::Busy) => {
                        if configured_runtime {
                            managed_probe_error = Some(crate::java_download::JAVA_PROBE_BUSY_MESSAGE.to_string());
                        }
                        continue;
                    }
                    Err(crate::transaction_lock::LockError::Failed(error)) => {
                        check_java_search_cancelled(cancelled)?;
                        if configured_runtime {
                            managed_probe_error = Some(error);
                        }
                        continue;
                    }
                };
                Some(guard)
            } else {
                None
            };
            let resolved = if shared_java7 {
                // 允许自动选用网络游戏目录下的受管 Java 7。
                // 在上方持有实际运行库读锁，也要检查文件和父级都不是重解析点。
                (ensure_managed_java_path_safe(&local_path).is_ok() && local_path.is_file())
                    .then_some(local_path)
            } else if is_local_javaw_dir(&local_dir) {
                resolve_local_java_scan_path(&local_path)
            } else {
                None
            };
            let Some(path) = resolved else {
                continue;
            };
            if checked_java.insert(normalize_key(&path)) {
                let selected =
                    probe(&path).filter(|info| is_automatic_java_candidate(info, expected_major));
                check_java_search_cancelled(cancelled)?;
                if selected.is_some() {
                    return Ok(selected);
                }
            }
        }
    }
    check_java_search_cancelled(cancelled)?;
    managed_probe_error.map_or(Ok(None), Err)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JavaSearchStage {
    Environment,
    Registry,
    ManagedRuntime,
    Priority,
    Drives,
}

const AUTOMATIC_SEARCH_STAGES: &[JavaSearchStage] = &[
    JavaSearchStage::Environment,
    JavaSearchStage::Registry,
    JavaSearchStage::ManagedRuntime,
];
const DEEP_SEARCH_STAGES: &[JavaSearchStage] =
    &[JavaSearchStage::Priority, JavaSearchStage::Drives];

fn check_java_search_cancelled(cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    if cancelled() {
        Err("已取消".to_string())
    } else {
        Ok(())
    }
}

fn collect_java_search_source(
    stage: JavaSearchStage,
    game_dir: Option<&str>,
    expected_major: Option<u32>,
    local_only: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<PathBuf>, String> {
    check_java_search_cancelled(cancelled)?;
    let mut candidates = Vec::new();
    let mut seen_dirs = HashSet::new();
    match stage {
        JavaSearchStage::Environment => {
            collect_env_java_dirs(&mut candidates, &mut seen_dirs, local_only, cancelled)?
        }
        JavaSearchStage::Registry => {
            collect_registry_java_dirs(&mut candidates, &mut seen_dirs, local_only, cancelled)?
        }
        JavaSearchStage::ManagedRuntime => {
            candidates = managed_runtime_dirs(game_dir, expected_major, local_only, cancelled)?
        }
        JavaSearchStage::Priority => {
            candidates = priority_java_roots(game_dir);
            if local_only {
                candidates = candidates
                    .into_iter()
                    .filter_map(|path| resolve_local_java_scan_path(&path))
                    .collect();
            }
        }
        JavaSearchStage::Drives => candidates = local_drive_roots(),
    }
    check_java_search_cancelled(cancelled)?;
    Ok(candidates)
}

fn visit_java_installations(
    stages: &[JavaSearchStage],
    local_only: bool,
    cancelled: &dyn Fn() -> bool,
    sources: &mut dyn FnMut(JavaSearchStage) -> Result<Vec<PathBuf>, String>,
    visitor: &mut dyn FnMut(&Path) -> bool,
) -> Result<(), String> {
    let mut checked_java = HashSet::new();
    let mut visited_dirs = HashSet::new();
    let mut visit_dir = |dir: &Path| {
        let path = java_exe_path(dir);
        let path = if local_only {
            let Some(resolved) = resolve_local_java_scan_path(&path) else {
                return false;
            };
            resolved
        } else {
            path
        };
        checked_java.insert(normalize_key(&path)) && visitor(&path)
    };
    for &stage in stages {
        check_java_search_cancelled(cancelled)?;
        for dir in sources(stage)? {
            check_java_search_cancelled(cancelled)?;
            let matched = match stage {
                JavaSearchStage::Environment
                | JavaSearchStage::Registry
                | JavaSearchStage::ManagedRuntime => visit_dir(&dir),
                JavaSearchStage::Priority | JavaSearchStage::Drives => {
                    search_java_folder(&dir, &mut visited_dirs, cancelled, &mut visit_dir)?
                }
            };
            check_java_search_cancelled(cancelled)?;
            if matched {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn collect_env_java_dirs(
    candidate_dirs: &mut Vec<PathBuf>,
    seen_dirs: &mut HashSet<String>,
    local_only: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    for dir in environment_java_dirs() {
        check_java_search_cancelled(cancelled)?;
        add_java_dir_if_valid(&dir, candidate_dirs, seen_dirs, local_only);
    }
    Ok(())
}

fn environment_java_dirs() -> Vec<PathBuf> {
    let mut dirs = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_default();
    if let Some(java_home) = std::env::var_os("JAVA_HOME") {
        let home = PathBuf::from(java_home);
        dirs.extend([home.join("bin"), home]);
    }
    dirs
}

fn collect_registry_java_dirs(
    candidate_dirs: &mut Vec<PathBuf>,
    seen_dirs: &mut HashSet<String>,
    local_only: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    for dir in registry_java_dirs(cancelled)? {
        check_java_search_cancelled(cancelled)?;
        add_java_dir_if_valid(&dir, candidate_dirs, seen_dirs, local_only);
    }
    Ok(())
}

#[cfg(windows)]
fn registry_java_dirs(cancelled: &dyn Fn() -> bool) -> Result<Vec<PathBuf>, String> {
    Ok(registry::java_homes(cancelled)?
        .into_iter()
        .map(|home| home.join("bin"))
        .collect())
}

#[cfg(not(windows))]
fn registry_java_dirs(cancelled: &dyn Fn() -> bool) -> Result<Vec<PathBuf>, String> {
    check_java_search_cancelled(cancelled)?;
    Ok(Vec::new())
}

fn managed_runtime_dir(game_dir: Option<&str>) -> Option<PathBuf> {
    let game_dir = game_dir?;
    std::path::absolute(crate::instance::resolve_game_dir(game_dir).join("runtime")).ok()
}

fn managed_runtime_dirs(
    game_dir: Option<&str>,
    expected_major: Option<u32>,
    local_only: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<PathBuf>, String> {
    let Some(runtime) = managed_runtime_dir(game_dir) else {
        return Ok(Vec::new());
    };
    if (local_only && expected_major != Some(7) && !is_local_java_scan_path(&runtime))
        || ensure_managed_java_path_safe(&runtime).is_err()
    {
        return Ok(Vec::new());
    }

    let directories = match expected_major {
        Some(major) => return Ok(vec![runtime.join(format!("jre-{major}")).join("bin")]),
        None => {
            let mut directories = Vec::new();
            for entry in std::fs::read_dir(&runtime)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
            {
                check_java_search_cancelled(cancelled)?;
                let name = entry.file_name();
                let major = name
                    .to_str()
                    .and_then(|name| name.strip_prefix("jre-"))
                    .and_then(|major| major.parse::<u32>().ok());
                if major.is_some_and(|major| name == std::ffi::OsStr::new(&format!("jre-{major}")))
                {
                    directories.push(entry.path());
                }
            }
            directories
        }
    };
    let mut candidates = Vec::new();
    for directory in directories {
        check_java_search_cancelled(cancelled)?;
        let bin = directory.join("bin");
        if ensure_managed_java_path_safe(&java_exe_path(&bin)).is_ok()
            && if local_only {
                is_local_javaw_dir(&bin)
            } else {
                is_javaw_dir(&bin)
            }
        {
            candidates.push(bin);
        }
    }
    Ok(candidates)
}

fn priority_java_roots(game_dir: Option<&str>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(windows)]
    for drive in local_drive_roots() {
        // 先找各盘上常见的 JDK 目录，盘符根目录仍由全盘阶段递归覆盖。
        for folder in [
            "Java",
            "JDK",
            "JRE",
            "Program Files/Java",
            "Program Files/Azul Systems",
            "Program Files/Eclipse Adoptium",
            "Program Files/BellSoft",
            "Program Files/Semeru",
        ] {
            roots.push(drive.join(folder));
        }
    }
    if let Some(game_dir) = game_dir.map(str::trim).filter(|v| !v.is_empty()) {
        let game_dir = PathBuf::from(game_dir);
        roots.push(game_dir.join("runtime"));
        roots.push(game_dir.clone());
        if let Some(parent) = game_dir.parent() {
            roots.push(parent.to_path_buf());
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            roots.push(parent.to_path_buf());
        }
    }

    if let Some(user) = user_home_dir() {
        roots.push(user.join(".jdks"));
        roots.push(user.join(".sdkman").join("candidates").join("java"));
        roots.push(user.join(".gradle").join("jdks"));
        roots.push(user.join("AppData").join("Local").join("Programs"));
        roots.push(user);
    }
    roots
}

fn search_java_folder(
    start: &Path,
    visited_dirs: &mut HashSet<PathBuf>,
    cancelled: &dyn Fn() -> bool,
    visitor: &mut dyn FnMut(&Path) -> bool,
) -> Result<bool, String> {
    let executable_name = if cfg!(windows) { "javaw.exe" } else { "java" };
    let mut pending = vec![start.to_path_buf()];
    while let Some(dir) = pending.pop() {
        check_java_search_cancelled(cancelled)?;
        // 保留路径原有大小写，避免把启用大小写敏感的不同目录合并。
        if !visited_dirs.insert(dir.clone()) {
            continue;
        }
        // 目录在排队后可能变成重解析点，遍历前再次检查末级目录。
        if !std::fs::symlink_metadata(&dir).is_ok_and(|meta| is_safe_scan_metadata(&meta)) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            // 部分目录可以按文件名访问，但无法枚举目录内容。
            check_java_search_cancelled(cancelled)?;
            if is_local_javaw_dir(&dir) && visitor(&dir) {
                check_java_search_cancelled(cancelled)?;
                return Ok(true);
            }
            continue;
        };
        let mut candidate_checked = false;
        for entry in entries.flatten() {
            check_java_search_cancelled(cancelled)?;
            // 先用枚举得到的文件名过滤，再检查实际的 Java 文件及路径。
            if !candidate_checked && entry.file_name().eq_ignore_ascii_case(executable_name) {
                candidate_checked = true;
                if is_local_javaw_dir(&dir) && visitor(&dir) {
                    check_java_search_cancelled(cancelled)?;
                    return Ok(true);
                }
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if is_safe_scan_directory(&entry, &file_type) {
                pending.push(entry.path());
            }
        }
    }
    Ok(false)
}

fn is_safe_scan_metadata(metadata: &std::fs::Metadata) -> bool {
    if !metadata.is_dir() {
        return false;
    }
    #[cfg(windows)]
    {
        !is_java_reparse_point(metadata)
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn is_safe_scan_directory(entry: &std::fs::DirEntry, file_type: &std::fs::FileType) -> bool {
    if !file_type.is_dir() || file_type.is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        return entry
            .metadata()
            .is_ok_and(|metadata| is_safe_scan_metadata(&metadata));
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn add_java_dir_if_valid(
    dir: &Path,
    candidate_dirs: &mut Vec<PathBuf>,
    seen_dirs: &mut HashSet<String>,
    local_only: bool,
) {
    if !dir.is_absolute() {
        return;
    }
    let dir = if local_only {
        let Some(resolved) =
            resolve_local_java_scan_path(dir).filter(|dir| is_local_javaw_dir(dir))
        else {
            return;
        };
        resolved
    } else {
        if !is_javaw_dir(dir) {
            return;
        }
        dir.to_path_buf()
    };
    if seen_dirs.insert(normalize_key(&dir)) {
        candidate_dirs.push(dir);
    }
}

fn is_javaw_dir(dir: &Path) -> bool {
    javaw_exe_path(dir).exists() && java_exe_path(dir).exists()
}

#[cfg(windows)]
fn is_local_javaw_dir(dir: &Path) -> bool {
    [javaw_exe_path(dir), java_exe_path(dir)]
        .iter()
        .all(|path| {
            std::fs::symlink_metadata(path).is_ok_and(|metadata| {
                if is_java_reparse_point(&metadata) {
                    resolve_local_java_scan_path(path).is_some_and(|target| target.is_file())
                } else {
                    metadata.is_file()
                }
            })
        })
}

#[cfg(not(windows))]
fn is_local_javaw_dir(dir: &Path) -> bool {
    is_javaw_dir(dir)
}

fn java_exe_path(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        dir.join("java.exe")
    }
    #[cfg(not(windows))]
    {
        dir.join("java")
    }
}

fn javaw_exe_path(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        dir.join("javaw.exe")
    }
    #[cfg(not(windows))]
    {
        dir.join("java")
    }
}

#[cfg(windows)]
fn local_drive_roots() -> Vec<PathBuf> {
    ('A'..='Z')
        .filter(|drive| is_local_java_drive(*drive))
        .map(|drive| PathBuf::from(format!("{drive}:\\")))
        .collect()
}

#[cfg(windows)]
fn is_local_java_drive(drive: char) -> bool {
    let root = [drive as u16, b':' as u16, b'\\' as u16, 0];
    is_local_java_root(&root)
}

#[cfg(windows)]
fn is_local_java_root(root: &[u16]) -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(root_path: *const u16) -> u32;
    }
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;
    // 先根据盘类型筛选，再读取目录，避免存在性检查唤醒已断开的网络映射。
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    matches!(
        kind,
        DRIVE_REMOVABLE | DRIVE_FIXED | DRIVE_CDROM | DRIVE_RAMDISK
    )
}

#[cfg(windows)]
fn is_local_java_scan_path(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};

    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                is_local_java_drive(letter.into())
            }
            Prefix::Verbatim(volume) if volume.to_str().is_some_and(is_volume_guid_name) => {
                let root: Vec<_> = prefix
                    .as_os_str()
                    .encode_wide()
                    .chain([b'\\' as u16, 0])
                    .collect();
                is_local_java_root(&root)
            }
            _ => false,
        },
        _ => false,
    }
}

#[cfg(windows)]
fn is_volume_guid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 44
        && bytes[..7].eq_ignore_ascii_case(b"Volume{")
        && bytes[43] == b'}'
        && bytes[7..43].iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[cfg(windows)]
fn is_java_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(windows)]
fn resolve_local_java_scan_path(path: &Path) -> Option<PathBuf> {
    resolve_local_java_scan_path_with(path, |path| {
        let metadata = std::fs::symlink_metadata(path)?;
        if is_java_reparse_point(&metadata) {
            return std::fs::read_link(path).map(Some);
        }
        Ok(None)
    })
}

#[cfg(windows)]
fn resolve_local_java_scan_path_with(
    path: &Path,
    read_alias: impl Fn(&Path) -> std::io::Result<Option<PathBuf>>,
) -> Option<PathBuf> {
    use std::path::Component;

    let mut path = std::path::absolute(path).ok()?;
    // 每次重定向先重新检查盘根，再读取目标路径的任何目录信息。
    'resolve: for _ in 0..=32 {
        if !is_local_java_scan_path(&path) {
            return None;
        }
        let mut components = path.components();
        let mut checked = PathBuf::from(components.next()?.as_os_str());
        if !matches!(components.next()?, Component::RootDir) {
            return None;
        }
        checked.push(r"\");
        while let Some(component) = components.next() {
            checked.push(component.as_os_str());
            if let Some(target) = read_alias(&checked).ok()? {
                let mut target = if target.is_absolute() {
                    target
                } else {
                    if matches!(target.components().next(), Some(Component::Prefix(_))) {
                        return None;
                    }
                    checked.parent()?.join(target)
                };
                let remaining = components.as_path();
                if !remaining.as_os_str().is_empty() {
                    target.push(remaining);
                }
                path = std::path::absolute(target).ok()?;
                continue 'resolve;
            }
        }
        return Some(checked);
    }
    None
}

#[cfg(not(windows))]
fn resolve_local_java_scan_path(path: &Path) -> Option<PathBuf> {
    Some(path.to_path_buf())
}

#[cfg(not(windows))]
fn is_local_java_scan_path(_path: &Path) -> bool {
    true
}

#[cfg(not(windows))]
fn local_drive_roots() -> Vec<PathBuf> {
    vec![PathBuf::from("/")]
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

fn normalize_key(path: &Path) -> String {
    crate::instance::normalized_path_task_key(path)
}

fn lock_discovered_managed_java(
    path: &Path,
    wait: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<crate::java_download::JavaProbeGuard>, crate::transaction_lock::LockError> {
    use crate::transaction_lock::LockError;
    ensure_managed_java_path_safe(path).map_err(LockError::Failed)?;
    let runtime = path
        .ancestors()
        .nth(2)
        .ok_or_else(|| LockError::Failed("Java 路径缺少受管运行库目录".to_string()))?;
    // PATH 与注册表发现的受管 Java 同样须取得运行库锁。
    crate::java_download::acquire_java_probe(runtime, wait, || check_java_search_cancelled(cancelled))
}

fn get_discovered_java_info(
    path: &Path,
    managed_key: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Option<JavaInfo> {
    let _managed_guard = if managed_key.zip(path.ancestors().nth(3)).is_some_and(|(key, runtime)| {
        crate::instance::normalized_path_task_key(runtime) == key
    }) {
        Some(lock_discovered_managed_java(path, Duration::ZERO, cancelled).ok().flatten()?)
    } else {
        None
    };
    get_java_info_cancelable(path, cancelled)
}

fn managed_java_location(game_dir: &str, path: &Path) -> Option<PathBuf> {
    let expected = managed_runtime_dir(Some(game_dir))?;
    if !path.is_absolute() {
        return None;
    }
    let is_managed = |candidate: &Path| {
        let Some(parent) = candidate.ancestors().nth(3) else { return false };
        if normalize_key(&expected) == normalize_key(parent) {
            return true;
        }
        // 本机盘符和 SMB 路径文本不同，但同一 runtime 目录的卷和文件身份相同。
        let identity = |folder: &Path| crate::mod_update::instance_directory_token(folder).ok().flatten();
        identity(&expected).zip(identity(parent)).is_some_and(|(left, right)| left == right)
    };
    if is_managed(path) {
        return Some(path.to_path_buf());
    }
    // 手选入口可来自目录外的快捷链接，后续探测和启动使用解析出的实际受管目标。
    path.canonicalize().ok().filter(|target| is_managed(target))
}

pub(crate) fn hold_managed_java_for_launch(
    game_dir: &str,
    java_executable: &Path,
) -> Result<Option<(PathBuf, crate::java_download::JavaProbeGuard)>, String> {
    use crate::transaction_lock::LockError;

    let Some(path) = managed_java_location(game_dir, java_executable) else {
        return Ok(None);
    };
    let guard = lock_discovered_managed_java(&path, crate::java_download::JAVA_PROBE_WAIT, &|| false)
        .map_err(|error| match error {
            LockError::Busy => crate::java_download::JAVA_PROBE_BUSY_MESSAGE.to_string(),
            LockError::Failed(error) => error,
        })?
        .ok_or("受管 Java 运行库已不存在，请重新选择 Java")?;
    ensure_managed_java_path_safe(&path)?;
    if !path.is_file() {
        return Err("受管 Java 程序已不存在，请重新选择 Java".to_string());
    }
    Ok(Some((path, guard)))
}

pub(crate) fn diagnostic_java_runtime(game_dir: &str, path: &Path) -> (Option<&'static str>, Option<JavaInfo>) {
    if !path.is_absolute() { return (None, None); }
    // 受管运行库的架构和版本在同一把读锁内探测。忙碌时诊断显示为未知。
    let guard = match hold_managed_java_for_launch(game_dir, path) {
        Ok(guard) => guard,
        Err(_) => return (None, None),
    };
    let path = guard.as_ref().map_or(path, |(path, _)| path.as_path());
    let architecture = java_executable_architecture(path);
    let info = architecture.and_then(|arch| get_java_info_for_architecture(path, arch, &|| false));
    (architecture, info)
}

pub(crate) fn get_java_info(path: &Path) -> Option<JavaInfo> {
    get_java_info_cancelable(path, &|| false)
}

fn get_java_info_cancelable(path: &Path, cancelled: &dyn Fn() -> bool) -> Option<JavaInfo> {
    get_java_info_for_architecture(path, java_executable_architecture(path)?, cancelled)
}

fn get_java_info_for_architecture(path: &Path, architecture: &str, cancelled: &dyn Fn() -> bool) -> Option<JavaInfo> {
    let output = run_java_version(path, Duration::from_secs(15), cancelled)?;
    let version = successful_java_version(&output)?;
    let major = extract_major(&version);
    Some(JavaInfo {
        path: path.to_string_lossy().to_string(),
        version,
        major,
        is_64_bit: java_architecture_is_64_bit(architecture),
        requires_confirmation: false,
    })
}

fn successful_java_version(output: &std::process::Output) -> Option<String> {
    // 运行时可能先打印版本再初始化失败；这种可执行文件不能用于自动选择或安装验证。
    if !output.status.success() {
        return None;
    }
    let mut text = String::new();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    parse_java_version(&text)
}

fn unconfirmed_java_candidate(path: &Path) -> Option<JavaInfo> {
    let architecture = java_executable_architecture(path)?;
    let version = read_java_release_version(path).unwrap_or_default();
    Some(JavaInfo {
        path: path.to_string_lossy().into_owned(),
        major: extract_major(&version),
        version,
        is_64_bit: java_architecture_is_64_bit(architecture),
        requires_confirmation: true,
    })
}

#[cfg(windows)]
fn verify_local_java(
    path: &Path,
    candidate: &JavaInfo,
    expected_major: Option<u32>,
    managed_key: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Option<JavaInfo> {
    if cancelled()
        || !candidate.is_64_bit
        || expected_major.is_some_and(|major| candidate.major != 0 && candidate.major != major)
        || !signature::is_trusted_runtime(path)
    {
        return None;
    }
    let info = get_discovered_java_info(path, managed_key, cancelled)?;
    (!cancelled() && java_info_matches_requirements(&info, expected_major, true)).then_some(info)
}

#[cfg(not(windows))]
fn verify_local_java(
    _path: &Path,
    _candidate: &JavaInfo,
    _expected_major: Option<u32>,
    _managed_key: Option<&str>,
    _cancelled: &dyn Fn() -> bool,
) -> Option<JavaInfo> {
    None
}

const MAX_JAVA_RELEASE_BYTES: u64 = 64 * 1024;

fn read_java_release_version(executable: &Path) -> Option<String> {
    use std::io::Read;

    let bin = executable.parent()?;
    if !bin.file_name()?.to_str()?.eq_ignore_ascii_case("bin") {
        return None;
    }
    let release = resolve_local_java_scan_path(&bin.parent()?.join("release"))?;
    if !std::fs::symlink_metadata(&release).ok()?.is_file() {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 即使文件在检查之后被替换，也不跟随新的重解析点。
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(release).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_JAVA_RELEASE_BYTES {
        return None;
    }
    #[cfg(windows)]
    if is_java_reparse_point(&metadata) {
        return None;
    }
    let mut contents = String::new();
    file.take(MAX_JAVA_RELEASE_BYTES + 1)
        .read_to_string(&mut contents)
        .ok()?;
    if contents.len() as u64 > MAX_JAVA_RELEASE_BYTES {
        return None;
    }
    let value = contents
        .trim_start_matches('\u{feff}')
        .lines()
        .find_map(|line| line.strip_prefix("JAVA_VERSION="))?;
    let version = value.trim().strip_prefix('"')?.strip_suffix('"')?;
    if version.len() > 128
        || extract_major(version) == 0
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+'))
    {
        return None;
    }
    Some(version.replace('_', "."))
}

fn java_architecture_is_64_bit(architecture: &str) -> bool {
    matches!(architecture, "x86_64" | "arm64" | "ia64")
}

#[cfg(windows)]
pub(crate) fn java_executable_architecture(path: &Path) -> Option<&'static str> {
    if !path.is_absolute() {
        return None;
    }
    windows_pe_architecture(&mut std::fs::File::open(path).ok()?)
}

#[cfg(not(windows))]
pub(crate) fn java_executable_architecture(path: &Path) -> Option<&'static str> {
    path.is_file().then_some(match std::env::consts::ARCH {
        "aarch64" => "arm64",
        architecture => architecture,
    })
}

#[cfg(all(test, windows))]
fn java_executable_is_64_bit(path: &Path) -> bool {
    java_executable_architecture(path).is_some_and(java_architecture_is_64_bit)
}

#[cfg(all(test, windows))]
fn windows_pe_is_64_bit<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Option<bool> {
    windows_pe_architecture(reader).map(java_architecture_is_64_bit)
}

#[cfg(windows)]
pub(crate) fn windows_pe_architecture<R: std::io::Read + std::io::Seek>(
    reader: &mut R,
) -> Option<&'static str> {
    use std::io::SeekFrom;

    let file_len = reader.seek(SeekFrom::End(0)).ok()?;
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut dos_header = [0u8; 64];
    reader.read_exact(&mut dos_header).ok()?;
    if &dos_header[..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes(dos_header[60..64].try_into().ok()?) as u64;
    if pe_offset < dos_header.len() as u64 || pe_offset.checked_add(24)? > file_len {
        return None;
    }
    reader.seek(SeekFrom::Start(pe_offset)).ok()?;
    let mut pe_header = [0u8; 24];
    reader.read_exact(&mut pe_header).ok()?;
    if &pe_header[..4] != b"PE\0\0" {
        return None;
    }
    let machine = u16::from_le_bytes(pe_header[4..6].try_into().ok()?);
    let optional_size = u16::from_le_bytes(pe_header[20..22].try_into().ok()?) as u64;
    if pe_offset.checked_add(24)?.checked_add(optional_size)? > file_len {
        return None;
    }
    let mut optional_magic = [0u8; 2];
    reader.read_exact(&mut optional_magic).ok()?;
    let magic = u16::from_le_bytes(optional_magic);
    // 同时核对机器类型和 PE 位数，路径名、脚本及版本文本都不能证明是 64 位。
    match (machine, magic) {
        (0x8664, 0x020b) if optional_size >= 112 => Some("x86_64"),
        (0xaa64, 0x020b) if optional_size >= 112 => Some("arm64"),
        (0x0200, 0x020b) if optional_size >= 112 => Some("ia64"),
        (0x014c, 0x010b) if optional_size >= 96 => Some("x86"),
        (0x01c0 | 0x01c4, 0x010b) if optional_size >= 96 => Some("arm"),
        _ => None,
    }
}

fn run_java_version(
    path: &Path,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Option<std::process::Output> {
    let mut command = Command::new(path);
    command
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        command.creation_flags(0x08000000);
    }

    collect_java_version_output_cancelable(&mut command, timeout, cancelled)
}

#[cfg(test)]
fn collect_java_version_output(
    command: &mut Command,
    timeout: Duration,
) -> Option<std::process::Output> {
    collect_java_version_output_cancelable(command, timeout, &|| false)
}

#[cfg(not(windows))]
fn collect_java_version_output_cancelable(
    command: &mut Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Option<std::process::Output> {
    if cancelled() {
        return None;
    }
    let mut child = command.spawn().ok()?;
    let start = Instant::now();
    loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(windows)]
const JAVA_OUTPUT_HALF_LIMIT: usize = 64 * 1024;

#[cfg(windows)]
#[derive(Default)]
struct JavaOutputCapture {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    truncated: bool,
}

#[cfg(windows)]
impl JavaOutputCapture {
    fn append(&mut self, bytes: &[u8]) {
        let head_len = bytes.len().min(JAVA_OUTPUT_HALF_LIMIT - self.head.len());
        self.head.extend_from_slice(&bytes[..head_len]);
        let bytes = &bytes[head_len..];
        let overflow = self
            .tail
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(JAVA_OUTPUT_HALF_LIMIT);
        let skip = overflow.saturating_sub(self.tail.len());
        if overflow > 0 {
            self.truncated = true;
            let remove = overflow.min(self.tail.len());
            self.tail.drain(..remove);
        }
        self.tail.extend(&bytes[skip..]);
    }

    fn into_bytes(mut self) -> Vec<u8> {
        if self.truncated {
            // 截断处换行，避免把两个残缺版本行拼成新的版本号。
            self.head.push(b'\n');
        }
        self.head.extend(self.tail);
        self.head
    }
}

#[cfg(windows)]
fn drain_java_pipe<T: std::io::Read + std::os::windows::io::AsRawHandle>(
    pipe: &mut T,
    capture: &mut JavaOutputCapture,
) -> std::io::Result<bool> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn PeekNamedPipe(
            pipe: *mut c_void,
            buffer: *mut c_void,
            buffer_size: u32,
            bytes_read: *mut u32,
            available: *mut u32,
            bytes_left: *mut u32,
        ) -> i32;
    }
    let mut available = 0;
    // 每条管道只有本函数读取，已确认可读的字节不会被其他读者抢走。
    let peeked = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if peeked == 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(109 | 232) => Ok(false),
            _ => Err(error),
        };
    }
    if available == 0 {
        return Ok(false);
    }
    let mut buffer = [0u8; 32 * 1024];
    let count = pipe.read(&mut buffer[..(available as usize).min(32 * 1024)])?;
    capture.append(&buffer[..count]);
    Ok(count > 0)
}

#[cfg(windows)]
fn collect_java_version_output_cancelable(
    command: &mut Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Option<std::process::Output> {
    run_bounded_java_process(command, timeout, cancelled).ok()
}

#[cfg(windows)]
pub(crate) fn run_bounded_java_process(
    command: &mut Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<std::process::Output, String> {
    if cancelled() {
        return Err("用户取消安装".to_string());
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动 Java 进程失败: {error}"))?;
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("无法取得 Java 进程输出".to_string());
    };
    let mut stdout_capture = JavaOutputCapture::default();
    let mut stderr_capture = JavaOutputCapture::default();
    let start = Instant::now();
    let failure = loop {
        if cancelled() {
            break "用户取消安装".to_string();
        }
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => break format!("等待 Java 进程失败: {error}"),
        };
        // 交替排空两条管道；缓存满后仍继续读取，避免 JVM 被日志反压卡住。
        let stdout_read = drain_java_pipe(&mut stdout, &mut stdout_capture);
        let stderr_read = drain_java_pipe(&mut stderr, &mut stderr_capture);
        let (Ok(stdout_read), Ok(stderr_read)) = (stdout_read, stderr_read) else {
            break "读取 Java 进程输出失败".to_string();
        };
        if let Some(status) = status {
            if !stdout_read && !stderr_read {
                // 子进程已经退出时不等待 EOF，后代可能仍持有继承的写端。
                return Ok(std::process::Output {
                    status,
                    stdout: stdout_capture.into_bytes(),
                    stderr: stderr_capture.into_bytes(),
                });
            }
        }
        if start.elapsed() >= timeout {
            break format!("Java 进程执行超过 {} 秒", timeout.as_secs());
        }
        if !stdout_read && !stderr_read {
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let stopped = child.kill().is_ok() || child.try_wait().is_ok_and(|status| status.is_some());
    if stopped {
        let _ = child.wait();
    }
    Err(format!(
        "{failure}{}{}",
        if stopped {
            ""
        } else {
            "。无法停止 Java 子进程"
        },
        java_process_diagnostic(&stdout_capture.into_bytes(), &stderr_capture.into_bytes())
    ))
}

#[cfg(windows)]
pub(crate) fn java_process_diagnostic(stdout: &[u8], stderr: &[u8]) -> String {
    // stdout 和 stderr 各保留尾部，避免长输出挤掉实际报错。
    let mut parts = Vec::new();
    let code_page = crate::launch::process_output_code_page();
    for bytes in [stdout, stderr] {
        let text = bytes
            .split_inclusive(|byte| *byte == b'\n')
            .map(|line| crate::launch::decode_log_line(line, code_page))
            .collect::<String>();
        let tail = text.trim().chars().rev().take(2048).collect::<Vec<_>>();
        if !tail.is_empty() {
            parts.push(tail.into_iter().rev().collect::<String>());
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("\n{}", parts.join("\n"))
    }
}

fn parse_java_version(output: &str) -> Option<String> {
    for line in output.lines() {
        let line = line.trim();
        let lower = line.to_ascii_lowercase();
        // 环境变量提示也可能含 version 和引号，只接受 JVM 自身的版本行。
        let Some(prefix) = ["openjdk ", "java "]
            .into_iter()
            .find(|prefix| lower.starts_with(*prefix))
        else {
            continue;
        };
        let value = &line[prefix.len()..];
        let version = if value.to_ascii_lowercase().starts_with("version \"") {
            value[9..].split_once('"').map(|(version, _)| version)
        } else {
            value.split_whitespace().next()
        };
        if let Some(version) = version {
            return Some(version.replace('_', "."));
        }
    }
    None
}

fn extract_major(version: &str) -> u32 {
    // 旧版 1.x 取第二段；预发布、构建及更新后缀不属于主版本数字。
    let version = version.strip_prefix("1.").unwrap_or(version);
    version
        .split(['.', '-', '+', '_'])
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod version_tests {
    use super::{extract_major, parse_java_version};

    #[cfg(windows)]
    #[test]
    fn java探测失败时不使用已输出的版本号() {
        use std::os::windows::process::ExitStatusExt;

        let mut output = std::process::Output {
            status: std::process::ExitStatus::from_raw(1),
            stdout: Vec::new(),
            stderr: b"openjdk version \"21.0.7\"\n".to_vec(),
        };
        assert_eq!(super::successful_java_version(&output), None);
        output.status = std::process::ExitStatus::from_raw(0);
        assert_eq!(
            super::successful_java_version(&output).as_deref(),
            Some("21.0.7")
        );
    }

    #[test]
    fn java_version_ignores_environment_option_diagnostics() {
        for prefix in [
            "Picked up _JAVA_OPTIONS: -Dapp.version=\"21\"",
            "NOTE: Picked up JDK_JAVA_OPTIONS: -Dversion=\"8\"",
            "Picked up JAVA_TOOL_OPTIONS: -Dversion=\"17\"",
        ] {
            let output = format!(
                "{prefix}\nopenjdk version \"25.0.3\" 2026-04-21\nOpenJDK 64-Bit Server VM"
            );
            assert_eq!(parse_java_version(&output).as_deref(), Some("25.0.3"));
            assert_eq!(parse_java_version(prefix), None);
        }
        assert_eq!(
            parse_java_version("java 25 2025-09-16").as_deref(),
            Some("25")
        );
    }

    #[test]
    fn java_version_output_keeps_prerelease_build_and_legacy_major() {
        for (output, expected_version, expected_major) in [
            ("openjdk version \"21-ea\"", "21-ea", 21),
            ("openjdk version \"25-ea+12\"", "25-ea+12", 25),
            ("openjdk 25-ea 2025-09-16", "25-ea", 25),
            ("java version \"21+35-LTS\"", "21+35-LTS", 21),
            ("openjdk version \"17.0.12+7-LTS\"", "17.0.12+7-LTS", 17),
            ("openjdk version \"21.0.1+vendor\"", "21.0.1+vendor", 21),
            ("java version \"1.8.0_202\"", "1.8.0.202", 8),
            ("java version \"1.8.0_202-b08\"", "1.8.0.202-b08", 8),
            ("openjdk version \"21.0.2\"", "21.0.2", 21),
            ("openjdk version \"17\"", "17", 17),
        ] {
            let version = parse_java_version(output).expect("应解析出 Java 版本字符串");
            assert_eq!(version, expected_version, "{output}");
            assert_eq!(extract_major(&version), expected_major, "{output}");
        }
        assert_eq!(extract_major("1.8.0_202"), 8);
        assert_eq!(extract_major("1.8_202"), 8);
    }

    #[test]
    fn java_version_output_rejects_invalid_major_fields() {
        for invalid in [
            "",
            "ea",
            "21ea",
            "25release",
            "-21",
            "+21",
            "1.",
            "1.ea",
            "1.8ea",
            "1.-8",
            "２１-ea",
            "4294967296-ea",
        ] {
            let output = format!("openjdk version \"{invalid}\"");
            let version = parse_java_version(&output).expect("版本字段应保留给主版本校验");
            assert_eq!(extract_major(&version), 0, "{invalid}");
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Write;

    const CHILD_MODE_ENV: &str = "OAOI_JAVA_PROBE_TEST_CHILD_MODE";
    const CHILD_READY_ENV: &str = "OAOI_JAVA_PROBE_TEST_READY_FILE";

    struct JavaSearchFixture(PathBuf);

    impl JavaSearchFixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "oaoi-java-search-cancel-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn candidate(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(&path).unwrap();
            // 目录遍历测试只使用空文件和注入的探测函数，不运行本机 Java。
            std::fs::write(path.join("java.exe"), []).unwrap();
            std::fs::write(path.join("javaw.exe"), []).unwrap();
            path
        }
    }

    impl Drop for JavaSearchFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cancelled_java_search_does_not_load_sources_or_visit_directories() {
        assert!(visit_java_installations(
            AUTOMATIC_SEARCH_STAGES,
            false,
            &|| true,
            &mut |_| panic!("预取消后不应收集路径或枚举磁盘"),
            &mut |_| panic!("预取消后不应探测 Java"),
        )
        .unwrap_err()
        .contains("取消"));
        let mut visited = HashSet::new();
        assert!(search_java_folder(
            Path::new("must-not-be-visited"),
            &mut visited,
            &|| true,
            &mut |_| panic!("预取消后不应探测 Java"),
        )
        .is_err());
        assert!(visited.is_empty());
    }

    #[test]
    fn 手动查找支持预取消且不会影响其他查找() {
        let early_id = format!("test-java-scan-{:x}", rand::random::<u64>());
        cancel_find_java(early_id.clone()).unwrap();
        assert!(JavaSearch::register(Some(early_id)).is_err());

        let active_id = format!("test-java-scan-{:x}", rand::random::<u64>());
        let search = JavaSearch::register(Some(active_id.clone())).unwrap();
        let other = JavaSearch::register(None).unwrap();
        assert!(JavaSearch::register(Some(active_id.clone())).is_err());
        cancel_find_java(active_id.clone()).unwrap();
        assert!(search.is_cancelled());
        assert!(!other.is_cancelled());
        drop(search);
        assert!(JavaSearch::register(Some(active_id)).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn 手动查找在访问文件系统前排除网络共享路径() {
        for path in [r"\\server\share\jdk", r"\\?\UNC\server\share\jdk"] {
            assert!(!is_local_java_scan_path(Path::new(path)));
        }
    }

    #[cfg(windows)]
    #[test]
    fn 手动查找只解析指向本地的多级别名() {
        let initial = Path::new(r"C:\java-alias\bin\java.exe");
        let root = Path::new(r"C:\java-alias");
        let target = PathBuf::from(r"C:\java-target");
        let read_alias = |path: &Path| {
            if path == root {
                Ok(Some(PathBuf::from(r".\java-second-alias")))
            } else if path == Path::new(r"C:\java-second-alias") {
                Ok(Some(target.clone()))
            } else {
                assert!(path.starts_with(&target));
                Ok(None)
            }
        };
        assert_eq!(
            resolve_local_java_scan_path_with(initial, read_alias),
            Some(target.join("bin").join("java.exe"))
        );
        assert_eq!(
            resolve_local_java_scan_path_with(initial, |path| {
                assert_eq!(path, root);
                Ok(Some(PathBuf::from(r"\\server\share\java")))
            }),
            None
        );
    }

    #[test]
    fn automatic_java_match_skips_remaining_candidates_and_disk_sources() {
        let fixture = JavaSearchFixture::new();
        let first = fixture.candidate("first/bin");
        let later = fixture.candidate("later/bin");
        let mut stages = Vec::new();
        let mut probes = Vec::new();
        visit_java_installations(
            AUTOMATIC_SEARCH_STAGES,
            false,
            &|| false,
            &mut |stage| {
                stages.push(stage);
                Ok(vec![first.clone(), later.clone()])
            },
            &mut |path| {
                probes.push(path.to_path_buf());
                true
            },
        )
        .unwrap();
        assert_eq!(stages, [JavaSearchStage::Environment]);
        assert_eq!(probes, [first.join("java.exe")]);
    }

    #[test]
    fn automatic_java_lookup_skips_incompatible_candidates_and_stops_at_each_stage() {
        let fixture = JavaSearchFixture::new();
        let wrong_major = fixture.candidate("wrong-major/bin");
        let x86 = fixture.candidate("x86/bin");
        let unreadable = fixture.candidate("unreadable/bin");
        let matched = fixture.candidate("matched/bin");
        let later = fixture.candidate("later/bin");
        let stages = AUTOMATIC_SEARCH_STAGES;
        for (matched_stage_index, matched_stage) in stages.iter().enumerate() {
            let mut visited_stages = Vec::new();
            let mut probed = Vec::new();
            let selected = select_automatic_java(
                8,
                &|| false,
                None,
                &mut |stage| {
                    visited_stages.push(stage);
                    let mut candidates = if stage == JavaSearchStage::Environment {
                        vec![wrong_major.clone(), x86.clone(), unreadable.clone()]
                    } else {
                        Vec::new()
                    };
                    if stage == *matched_stage {
                        candidates.extend([matched.clone(), later.clone()]);
                    }
                    Ok(candidates)
                },
                &mut |path| {
                    probed.push(path.to_path_buf());
                    assert_ne!(path, later.join("java.exe"));
                    if path == unreadable.join("java.exe") {
                        return None;
                    }
                    Some(JavaInfo {
                        path: path.to_string_lossy().into_owned(),
                        version: "test".to_string(),
                        major: if path == wrong_major.join("java.exe") {
                            21
                        } else {
                            8
                        },
                        is_64_bit: path != x86.join("java.exe"),
                        requires_confirmation: false,
                    })
                },
            )
            .unwrap()
            .expect("自动查询应跳过不匹配的版本和位数，返回匹配项");
            assert_eq!(Path::new(&selected.path), matched.join("java.exe"));
            assert_eq!(visited_stages, stages[..=matched_stage_index]);
            assert_eq!(
                probed,
                [
                    wrong_major.join("java.exe"),
                    x86.join("java.exe"),
                    unreadable.join("java.exe"),
                    matched.join("java.exe"),
                ]
            );
        }
    }

    #[test]
    fn automatic_java_lookup_returns_none_after_all_sources_are_exhausted() {
        let mut visited_stages = Vec::new();
        let selected = select_automatic_java(
            21,
            &|| false,
            None,
            &mut |stage| {
                visited_stages.push(stage);
                Ok(Vec::new())
            },
            &mut |_| panic!("没有候选时不应启动 Java 探测"),
        )
        .unwrap();
        assert!(selected.is_none());
        assert_eq!(visited_stages, AUTOMATIC_SEARCH_STAGES);
    }

    #[test]
    fn 自动查找跳过相对路径和网络路径并立即选择首个本地匹配() {
        let fixture = JavaSearchFixture::new();
        let local = fixture.candidate("local/bin");
        let requested_network_root = Path::new(r"\\server\share\game\runtime");
        let selected = select_automatic_java(
            21,
            &|| false,
            Some(requested_network_root),
            &mut |stage| {
                assert_eq!(stage, JavaSearchStage::Environment);
                Ok(vec![
                    PathBuf::from("relative/bin"),
                    PathBuf::from(r"\\server\share\java\bin"),
                    local.clone(),
                ])
            },
            &mut |path| {
                assert_eq!(path, local.join("java.exe"));
                Some(JavaInfo {
                    path: path.to_string_lossy().into_owned(),
                    version: "21".to_string(),
                    major: 21,
                    is_64_bit: true,
                    requires_confirmation: false,
                })
            },
        )
        .unwrap()
        .expect("应选择本地 Java");
        assert_eq!(Path::new(&selected.path), local.join("java.exe"));
    }

    #[cfg(windows)]
    #[test]
    fn 共享目录只自动探测固定的受管_java7() {
        let fixture = JavaSearchFixture::new();
        let local_bin = fixture.candidate(".minecraft/runtime/jre-7/bin");
        let arbitrary_bin = fixture.candidate("untrusted/bin");
        let Some(remote) = crate::windows_paths::test_support::unc_alias(&fixture.0) else {
            return;
        };
        let game_dir = remote.join(".minecraft");
        let game_dir_text = game_dir.to_str().unwrap();
        let runtime = managed_runtime_dir(Some(game_dir_text)).unwrap();
        let remote_bin = runtime.join("jre-7/bin");
        let dirs = managed_runtime_dirs(Some(game_dir_text), Some(7), true, &|| false).unwrap();
        assert_eq!(dirs, [remote_bin.clone()]);
        let remote_exe = remote_bin.join("java.exe");
        let selected = select_automatic_java(
            7,
            &|| false,
            Some(&runtime),
            &mut |stage| Ok(match stage {
                JavaSearchStage::Environment => vec![remote.join("untrusted/bin")],
                JavaSearchStage::ManagedRuntime => dirs.clone(),
                _ => Vec::new(),
            }),
            &mut |path| {
                assert_eq!(path, remote_exe);
                Some(JavaInfo {
                    path: path.to_string_lossy().into_owned(),
                    version: "1.7.0_80".to_string(),
                    major: 7,
                    is_64_bit: true,
                    requires_confirmation: false,
                })
            },
        ).unwrap().unwrap();
        assert_eq!(Path::new(&selected.path), remote_exe);
        let guard = hold_managed_java_for_launch(game_dir_text, &local_bin.join("java.exe"))
            .unwrap().unwrap();
        let local_runtime = local_bin.parent().unwrap();
        let displaced = local_runtime.with_file_name("previous-java");
        assert!(crate::windows_paths::move_path_to_vacant_name(local_runtime, &displaced).is_err());
        assert!(hold_managed_java_for_launch(game_dir_text, &arbitrary_bin.join("java.exe"))
            .unwrap().is_none());
        drop(guard);
        crate::windows_paths::move_path_to_vacant_name(local_runtime, &displaced).unwrap();
    }

    #[test]
    fn automatic_java_lookup_keeps_cancellation_after_a_matching_probe() {
        let fixture = JavaSearchFixture::new();
        let candidate = fixture.candidate("matching/bin");
        let cancelled = Cell::new(false);
        let result = select_automatic_java(
            21,
            &|| cancelled.get(),
            None,
            &mut |_| Ok(vec![candidate.clone()]),
            &mut |path| {
                cancelled.set(true);
                Some(JavaInfo {
                    path: path.to_string_lossy().into_owned(),
                    version: "21.0.1".to_string(),
                    major: 21,
                    is_64_bit: true,
                    requires_confirmation: false,
                })
            },
        );
        assert!(result.err().is_some_and(|error| error.contains("取消")));
    }

    #[test]
    fn java_directory_scan_stops_after_cancellation_during_probe() {
        let fixture = JavaSearchFixture::new();
        fixture.candidate("first/bin");
        fixture.candidate("later/bin");
        let cancelled = Cell::new(false);
        let mut probes = 0;
        let result = visit_java_installations(
            DEEP_SEARCH_STAGES,
            true,
            &|| cancelled.get(),
            &mut |stage| match stage {
                JavaSearchStage::Priority => Ok(vec![fixture.0.clone()]),
                _ => panic!("遍历中取消后不应继续扫描磁盘"),
            },
            &mut |_| {
                probes += 1;
                cancelled.set(true);
                false
            },
        );
        assert!(result.unwrap_err().contains("取消"));
        assert_eq!(probes, 1);
    }

    #[test]
    fn java_directory_match_stops_traversal_but_manual_visitor_keeps_all() {
        let fixture = JavaSearchFixture::new();
        let first = fixture.candidate("first/bin");
        let second = fixture.candidate("second/bin");
        let mut visited = HashSet::new();
        let mut probes = 0;
        assert!(
            search_java_folder(&first, &mut visited, &|| false, &mut |_| {
                probes += 1;
                true
            },)
            .unwrap()
        );
        assert_eq!(probes, 1);
        assert_eq!(visited.len(), 1);

        let mut stages = Vec::new();
        let mut manual_probes = Vec::new();
        let stages_to_scan = [AUTOMATIC_SEARCH_STAGES, DEEP_SEARCH_STAGES].concat();
        visit_java_installations(
            &stages_to_scan,
            false,
            &|| false,
            &mut |stage| {
                stages.push(stage);
                Ok(match stage {
                    JavaSearchStage::Environment => vec![first.clone()],
                    JavaSearchStage::Registry => vec![first.clone()],
                    JavaSearchStage::ManagedRuntime => Vec::new(),
                    JavaSearchStage::Priority => vec![fixture.0.clone()],
                    JavaSearchStage::Drives => vec![fixture.0.clone()],
                })
            },
            &mut |path| {
                manual_probes.push(path.to_path_buf());
                false
            },
        )
        .unwrap();
        manual_probes.sort();
        let mut expected = vec![first.join("java.exe"), second.join("java.exe")];
        expected.sort();
        assert_eq!(manual_probes, expected);
        assert_eq!(stages, stages_to_scan);
    }

    #[test]
    fn scan_finds_complete_runtime_under_incomplete_java_directory() {
        let fixture = JavaSearchFixture::new();
        let bin = fixture.candidate("custom programs/embedded runtime/bin");
        let parent = fixture.0.join("custom programs");
        std::fs::write(parent.join("javaw.exe"), []).unwrap();

        let mut visited = HashSet::new();
        let mut candidates = Vec::new();
        assert!(
            !search_java_folder(&fixture.0, &mut visited, &|| false, &mut |dir| {
                candidates.push(dir.to_path_buf());
                false
            })
            .unwrap()
        );
        assert_eq!(candidates, vec![bin]);
    }

    fn pe_fixture(machine: u16, magic: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 64 + 24 + 240];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&64u32.to_le_bytes());
        bytes[64..68].copy_from_slice(b"PE\0\0");
        bytes[68..70].copy_from_slice(&machine.to_le_bytes());
        bytes[84..86].copy_from_slice(&240u16.to_le_bytes());
        bytes[88..90].copy_from_slice(&magic.to_le_bytes());
        bytes
    }

    #[test]
    fn 深扫提取版本但不会信任只有版本信息的程序() {
        let fixture = JavaSearchFixture::new();
        let bin = fixture.candidate("portable tools/21java/BIN");
        let executable = bin.join("java.exe");
        std::fs::write(&executable, pe_fixture(0x8664, 0x020b)).unwrap();
        std::fs::write(
            bin.parent().unwrap().join("release"),
            "IMPLEMENTOR=\"Azul Systems, Inc.\"\r\nJAVA_RUNTIME_VERSION=\"21.0.9+10-LTS\"\r\nJAVA_VERSION=\"21.0.9\"\r\n",
        )
        .unwrap();

        let mut candidates = Vec::new();
        visit_java_installations(
            DEEP_SEARCH_STAGES,
            true,
            &|| false,
            &mut |_| Ok(vec![fixture.0.clone()]),
            &mut |path| {
                candidates.extend(unconfirmed_java_candidate(path));
                false
            },
        )
        .unwrap();
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(Path::new(&candidate.path), executable);
        assert_eq!(candidate.version, "21.0.9");
        assert_eq!(candidate.major, 21);
        assert!(candidate.is_64_bit);
        assert!(candidate.requires_confirmation);
        assert!(!is_automatic_java_candidate(candidate, 21));
        assert!(find_local_automatic_java(
            None,
            21,
            std::slice::from_ref(&candidate.path),
            false,
            &|| false,
        )
        .unwrap()
        .is_none());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "需要显式提供已安装且签名有效的 Java 21"]
    fn 本机签名_java_21_可自动选用() {
        let executable = std::env::var("OAOI_TEST_SIGNED_JAVA_21")
            .expect("请提供要验证的本机 Java 21 可执行文件");
        let started = Instant::now();
        let found = find_local_automatic_java(None, 21, std::slice::from_ref(&executable), false, &|| false)
            .unwrap()
            .expect("签名有效的本机 Java 应可直接用于自动启动");
        assert!(is_automatic_java_candidate(&found, 21));
        assert_eq!(
            normalize_key(Path::new(&found.path)),
            normalize_key(Path::new(&executable)),
        );
        println!("已有路径 {} 毫秒: {}", started.elapsed().as_millis(), found.path);

        let started = Instant::now();
        let discovered = find_local_automatic_java(None, 21, &[], true, &|| {
            started.elapsed() > Duration::from_secs(20)
        })
        .unwrap()
        .expect("无缓存的查找也应选出本机 Java 21");
        assert!(is_automatic_java_candidate(&discovered, 21));
        println!("无缓存 {} 毫秒: {}", started.elapsed().as_millis(), discovered.path);
    }

    #[test]
    fn 深扫缺少有效发行版信息时仍保留候选() {
        let fixture = JavaSearchFixture::new();
        let bin = fixture.candidate("portable/bin");
        let executable = bin.join("java.exe");
        std::fs::write(&executable, pe_fixture(0x8664, 0x020b)).unwrap();
        let release = bin.parent().unwrap().join("release");

        let assert_unknown = || {
            let candidate = unconfirmed_java_candidate(&executable).unwrap();
            assert!(candidate.requires_confirmation);
            assert!(candidate.version.is_empty());
            assert_eq!(candidate.major, 0);
        };
        assert_unknown();
        std::fs::write(&release, "JAVA_VERSION=\"21.0.9 unexpected\"\n").unwrap();
        assert_unknown();
        let mut oversized = b"JAVA_VERSION=\"21.0.9\"\n".to_vec();
        oversized.resize(MAX_JAVA_RELEASE_BYTES as usize + 1, b' ');
        std::fs::write(&release, oversized).unwrap();
        assert_unknown();
    }

    #[test]
    fn mod诊断在安装写锁释放后才读取受管java架构() {
        use std::sync::mpsc;
        let fixture = JavaSearchFixture::new();
        let game_dir = fixture.0.to_string_lossy().into_owned();
        let runtime = managed_runtime_dir(Some(&game_dir)).unwrap().join("jre-17");
        let bin = runtime.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("java.exe");
        std::fs::write(&exe, pe_fixture(0x8664, 0x020b)).unwrap();
        let writer = crate::java_download::try_acquire_java_install(&runtime).unwrap().unwrap();
        let (started, start) = mpsc::channel();
        let (done, finish) = mpsc::channel();
        let worker_exe = exe.clone();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            done.send(diagnostic_java_runtime(&game_dir, &worker_exe).0).unwrap();
        });
        start.recv().unwrap();
        assert_eq!(finish.recv_timeout(Duration::from_millis(150)), Err(mpsc::RecvTimeoutError::Timeout));
        std::fs::write(&exe, []).unwrap();
        drop(writer);
        assert_eq!(finish.recv_timeout(Duration::from_secs(5)).unwrap(), None);
        worker.join().unwrap();
    }

    #[test]
    fn java_architecture_detects_current_windows_executable() {
        let executable = std::env::current_exe().unwrap();
        let mut file = std::fs::File::open(&executable).unwrap();
        assert_eq!(
            windows_pe_is_64_bit(&mut file),
            Some(cfg!(target_pointer_width = "64"))
        );
        assert_eq!(
            java_executable_is_64_bit(&executable),
            cfg!(target_pointer_width = "64")
        );
    }

    #[test]
    fn java_architecture_reads_pe_and_rejects_untrusted_headers() {
        use std::io::Cursor;
        for (machine, magic, expected) in [
            (0x014c, 0x010b, Some(false)),
            (0x8664, 0x020b, Some(true)),
            (0xaa64, 0x020b, Some(true)),
            (0x014c, 0x020b, None),
            (0x8664, 0x010b, None),
            (0xffff, 0x020b, None),
        ] {
            assert_eq!(
                windows_pe_is_64_bit(&mut Cursor::new(pe_fixture(machine, magic))),
                expected
            );
        }
        let valid = pe_fixture(0x8664, 0x020b);
        for len in [0, 63, 64, 87, 89, valid.len() - 1] {
            assert_eq!(windows_pe_is_64_bit(&mut Cursor::new(&valid[..len])), None);
        }
        let mut invalid_offset = valid.clone();
        invalid_offset[60..64].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(windows_pe_is_64_bit(&mut Cursor::new(invalid_offset)), None);
        assert_eq!(
            windows_pe_is_64_bit(&mut Cursor::new(
                b"openjdk version \"1.8.0_482\"\nOpenJDK 64-Bit Server VM\n"
            )),
            None
        );
    }

    #[test]
    fn automatic_java_requires_verified_64_bit_and_manual_does_not() {
        use std::io::Cursor;
        let candidates = [
            ("32-bit", pe_fixture(0x014c, 0x010b)),
            ("unknown", b"script prints Java 64-Bit".to_vec()),
            ("64-bit", pe_fixture(0x8664, 0x020b)),
        ]
        .into_iter()
        .map(|(path, executable)| JavaInfo {
            path: path.to_string(),
            version: "1.8.0.482".to_string(),
            major: 8,
            is_64_bit: windows_pe_is_64_bit(&mut Cursor::new(executable)).unwrap_or(false),
            requires_confirmation: false,
        })
        .collect::<Vec<_>>();
        let automatic = candidates
            .iter()
            .find(|info| is_automatic_java_candidate(info, 8))
            .unwrap();
        assert_eq!(automatic.path, "64-bit");
        for info in &candidates {
            assert!(java_info_matches_requirements(info, Some(8), false));
            assert!(!java_info_matches_requirements(info, Some(17), false));
            assert_eq!(
                java_info_matches_requirements(info, None, true),
                info.path == "64-bit"
            );
        }
    }

    fn child_command(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "java_detect::tests::java_probe_output_child",
                "--nocapture",
            ])
            .env(CHILD_MODE_ENV, mode)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(0x08000000);
        command
    }

    #[test]
    fn java_probe_output_child() {
        let Ok(mode) = std::env::var(CHILD_MODE_ENV) else {
            return;
        };
        match mode.as_str() {
            "verbose" => {
                let mut stdout = std::io::stdout().lock();
                let mut stderr = std::io::stderr().lock();
                stdout.write_all(b"stdout-first-line\n").unwrap();
                let chunk = [b'x'; 4096];
                for _ in 0..512 {
                    stdout.write_all(&chunk).unwrap();
                    stderr.write_all(&chunk).unwrap();
                }
                stderr.write_all(b"\nopenjdk version \"25.0.1\"\n").unwrap();
            }
            "timeout" | "hold-pipes" => {
                std::thread::sleep(Duration::from_secs(3));
            }
            "cancel-ready" => {
                use std::os::windows::fs::OpenOptionsExt;
                let ready_path = std::env::var_os(CHILD_READY_ENV).unwrap();
                let mut ready = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .share_mode(0)
                    .open(ready_path)
                    .unwrap();
                ready.write_all(b"ready").unwrap();
                std::thread::sleep(Duration::from_secs(15));
                drop(ready);
            }
            "inherit-pipes" => {
                let mut command = child_command("hold-pipes");
                let descendant = command
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .unwrap();
                println!("descendant-pid={}", descendant.id());
                eprintln!("openjdk version \"21.0.2\"");
            }
            _ => panic!("未知 Java 探测测试模式"),
        }
        std::process::exit(0);
    }

    #[test]
    fn java_output_capture_keeps_bounded_head_and_tail() {
        let mut capture = JavaOutputCapture::default();
        let initial = vec![b'a'; JAVA_OUTPUT_HALF_LIMIT * 2];
        capture.append(&initial);
        assert_eq!(capture.head.len() + capture.tail.len(), initial.len());
        assert!(!capture.truncated);
        let final_chunk = vec![b'z'; JAVA_OUTPUT_HALF_LIMIT * 3];
        capture.append(&final_chunk);
        assert_eq!(
            capture.head.len() + capture.tail.len(),
            JAVA_OUTPUT_HALF_LIMIT * 2
        );
        let bytes = capture.into_bytes();
        assert_eq!(
            &bytes[..JAVA_OUTPUT_HALF_LIMIT],
            &initial[..JAVA_OUTPUT_HALF_LIMIT]
        );
        assert_eq!(bytes[JAVA_OUTPUT_HALF_LIMIT], b'\n');
        assert_eq!(
            &bytes[JAVA_OUTPUT_HALF_LIMIT + 1..],
            &final_chunk[..JAVA_OUTPUT_HALF_LIMIT]
        );

        let mut capture = JavaOutputCapture::default();
        for chunk in initial.chunks(317) {
            capture.append(chunk);
        }
        assert_eq!(capture.into_bytes(), initial);
    }

    #[test]
    fn java_probe_drains_both_streams_and_keeps_trailing_version() {
        let output =
            collect_java_version_output(&mut child_command("verbose"), Duration::from_secs(10))
                .expect("大量诊断日志不应堵塞 Java 探测");
        assert!(output.status.success());
        assert!(output.stdout.len() <= JAVA_OUTPUT_HALF_LIMIT * 2 + 1);
        assert!(output.stderr.len() <= JAVA_OUTPUT_HALF_LIMIT * 2 + 1);
        assert!(String::from_utf8_lossy(&output.stdout).contains("stdout-first-line"));
        assert_eq!(
            parse_java_version(&String::from_utf8_lossy(&output.stderr)).as_deref(),
            Some("25.0.1")
        );
    }

    #[test]
    fn java_probe_enforces_timeout_without_waiting_for_output() {
        let start = Instant::now();
        assert!(collect_java_version_output(
            &mut child_command("timeout"),
            Duration::from_millis(150)
        )
        .is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn java_probe_cancellation_kills_and_reaps_its_child() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = JavaSearchFixture::new();
        let ready_path = fixture.0.join("child-ready");
        let mut command = child_command("cancel-ready");
        command.env(CHILD_READY_ENV, &ready_path);
        let started = Instant::now();
        assert!(collect_java_version_output_cancelable(
            &mut command,
            Duration::from_secs(20),
            &|| ready_path.exists(),
        )
        .is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        let ready = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&ready_path)
            .expect("取消探测后不应遗留持有文件句柄的子进程");
        drop(ready);
    }

    #[test]
    fn java_probe_does_not_wait_for_inherited_pipe_eof() {
        let output = collect_java_version_output(
            &mut child_command("inherit-pipes"),
            Duration::from_secs(1),
        )
        .expect("Java 退出后不应等待后代进程关闭管道");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let pid = stdout
            .lines()
            .find_map(|line| line.strip_prefix("descendant-pid="))
            .unwrap();
        // 只结束本用例创建的后代；失败时它也会在三秒内自行退出。
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", pid])
            .creation_flags(0x08000000)
            .output();
        assert_eq!(
            parse_java_version(&String::from_utf8_lossy(&output.stderr)).as_deref(),
            Some("21.0.2")
        );
    }
}
