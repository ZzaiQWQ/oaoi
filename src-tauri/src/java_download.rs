use crate::downloader::event::DownloadEvent;
use crate::downloader::{
    DownloadCandidate, DownloadEngineOptions, DownloadManager, DownloadRequest,
};
use crate::installer::{
    archive_download_error, extract_archive_entry_with_progress, try_archive_candidates_with_wait,
    ArchiveCandidateError, ArchivePaths,
};
use crate::instance::{resolve_game_dir, scoped_task_key, unregister_cancel};
use crate::transaction_lock::LockError;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::Emitter;

const MAX_JAVA_ARCHIVE_ENTRIES: usize = 32_768;
const MAX_JAVA_ARCHIVE_FILE_SIZE: u64 = 1024 * 1024 * 1024;
const MAX_JAVA_ARCHIVE_TOTAL_SIZE: u64 = 4 * 1024 * 1024 * 1024;
pub(crate) const JAVA_PROBE_WAIT: Duration = Duration::from_secs(3);
pub(crate) const JAVA_PROBE_BUSY_MESSAGE: &str = "Java 运行库正在安装或更新，请稍后重试。";

#[derive(Clone, Copy)]
struct JavaArchiveLimits {
    max_entries: usize,
    max_file_size: u64,
    max_total_size: u64,
}

const JAVA_ARCHIVE_LIMITS: JavaArchiveLimits = JavaArchiveLimits {
    max_entries: MAX_JAVA_ARCHIVE_ENTRIES,
    max_file_size: MAX_JAVA_ARCHIVE_FILE_SIZE,
    max_total_size: MAX_JAVA_ARCHIVE_TOTAL_SIZE,
};

fn java_install_locks() -> &'static (Mutex<HashSet<String>>, Condvar) {
    static LOCKS: OnceLock<(Mutex<HashSet<String>>, Condvar)> = OnceLock::new();
    LOCKS.get_or_init(|| (Mutex::new(HashSet::new()), Condvar::new()))
}

pub(crate) struct JavaInstallGuard {
    #[cfg(windows)]
    _process_locks: [std::fs::File; 2],
    _slot: JavaInstallSlot,
}

struct JavaInstallSlot(String);

impl Drop for JavaInstallSlot {
    fn drop(&mut self) {
        let (locks, signal) = java_install_locks();
        if let Ok(mut active) = locks.lock() {
            active.remove(&self.0);
            signal.notify_all();
        }
    }
}

fn acquire_java_install(
    java_dir: &Path,
    cancel_name: Option<&str>,
    wait_progress: Option<&JavaProgress>,
) -> Result<JavaInstallGuard, String> {
    let (locks, signal) = java_install_locks();
    let mut last_wait_progress: Option<Instant> = None;
    loop {
        ensure_java_not_cancelled(cancel_name)?;
        if let Some(guard) = try_acquire_java_install(java_dir)? {
            // 锁释放与取消可能同时发生，取得锁后再核对任务状态。
            ensure_java_not_cancelled(cancel_name)?;
            return Ok(guard);
        }
        if let Some(progress) = wait_progress.filter(|_| {
            last_wait_progress.is_none_or(|last| last.elapsed() >= Duration::from_secs(15))
        }) {
            // 同版本运行库仍在安装时定期报告等待状态，避免首页把排队误判为停滞。
            progress.emit(serde_json::json!({
                "stage": "waiting",
                "detail": format!("等待其他任务安装 Java {}...", progress.major),
            }));
            last_wait_progress = Some(Instant::now());
        }
        let active = locks.lock().map_err(|_| "Java 安装锁已损坏".to_string())?;
        let _wait = signal
            .wait_timeout(active, std::time::Duration::from_millis(200))
            .map_err(|_| "Java 安装锁已损坏".to_string())?;
    }
}

#[cfg(windows)]
fn java_install_lock_path(java_dir: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    // 物理 runtime 目录限定作用域。受管 jre-N 使用固定名字，不依赖盘符、UNC 或大小写。
    let leaf = crate::instance::windows_ordinal_case_key(
        &java_dir.file_name().unwrap_or_default().to_string_lossy()
    );
    java_dir.with_file_name(format!(".oaoi-java-{:x}.lock", Sha256::digest(leaf.as_bytes())))
}

#[cfg(windows)]
fn legacy_java_install_lock_path(java_dir: &Path, key: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    java_dir.with_file_name(format!(".java-{:x}.lock", Sha256::digest(key.as_bytes())))
}

pub(crate) fn try_acquire_java_install(java_dir: &Path) -> Result<Option<JavaInstallGuard>, String> {
    let key = crate::instance::normalized_path_task_key(java_dir);
    let (locks, _) = java_install_locks();
    let slot = {
        let mut active = locks.lock().map_err(|_| "Java 安装锁已损坏".to_string())?;
        if !active.insert(key.clone()) {
            return Ok(None);
        }
        JavaInstallSlot(key)
    };
    // 仅在表中保留当前运行库的占位。共享盘卡住时，其他运行库仍能取得自己的槽位。
    #[cfg(windows)]
    let process_locks = {
        crate::downloader::fs::ensure_managed_path_safe(java_dir)?;
        let common = java_install_lock_path(java_dir);
        crate::downloader::fs::prepare_parent(&common)?;
        // 固定顺序先占公共锁。兼容同一别名下已经开始的旧版安装。
        let open = |path: &Path| match crate::transaction_lock::try_open_process_lock(path) {
            Ok(file) => Ok(Some(file)),
            Err(LockError::Busy) => Ok(None),
            Err(LockError::Failed(message)) => Err(message),
        };
        let Some(common) = open(&common)? else { return Ok(None) };
        let Some(legacy) = open(&legacy_java_install_lock_path(java_dir, &slot.0))? else {
            return Ok(None);
        };
        [common, legacy]
    };
    Ok(Some(JavaInstallGuard {
        #[cfg(windows)]
        _process_locks: process_locks,
        _slot: slot,
    }))
}

pub(crate) struct JavaProbeGuard {
    #[cfg(windows)]
    _handles: Vec<std::fs::File>,
    #[cfg(not(windows))]
    _local: JavaInstallGuard,
}

#[cfg(windows)]
fn open_shared_java_lock(path: &Path) -> Result<Option<std::fs::File>, LockError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    let report = |error| LockError::Failed(format!("读取 Java 运行库锁 {} 失败: {error}", path.display()));
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x1)
        .custom_flags(0x0020_0000)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => return Err(LockError::Busy),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => {
            return Ok(None);
        }
        Err(error) => return Err(report(error)),
    };
    let metadata = file.metadata().map_err(report)?;
    if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
        return Err(LockError::Failed(format!("Java 运行库锁不是普通文件: {}", path.display())));
    }
    Ok(Some(file))
}

#[cfg(windows)]
fn try_acquire_java_probe(java_dir: &Path) -> Result<Option<JavaProbeGuard>, LockError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    crate::downloader::fs::ensure_managed_path_safe(java_dir).map_err(LockError::Failed)?;
    let key = crate::instance::normalized_path_task_key(java_dir);
    let paths = [
        java_install_lock_path(java_dir),
        legacy_java_install_lock_path(java_dir, &key),
    ];
    let mut locks = [open_shared_java_lock(&paths[0])?, open_shared_java_lock(&paths[1])?];
    let mut handles = Vec::with_capacity(3);

    if locks.iter().any(Option::is_none) {
        // 只读共享或旧版本可能缺少锁。固定运行库目录，阻止尚未建锁的安装替换它。
        let report = |error| {
            LockError::Failed(format!("读取 Java 运行库 {} 失败: {error}", java_dir.display()))
        };
        match std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(java_dir)
        {
            Ok(directory) => {
                let metadata = directory.metadata().map_err(report)?;
                if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
                    return Err(LockError::Failed(format!(
                        "Java 运行库不是普通目录: {}", java_dir.display()
                    )));
                }
                handles.push(directory);
            }
            Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => {
                return Err(LockError::Busy);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(report(error)),
        }
        // 安装器可能刚创建锁，再检查曾缺失的锁即可，不释放已取得的读句柄。
        for (path, lock) in paths.iter().zip(&mut locks) {
            if lock.is_none() {
                *lock = open_shared_java_lock(path)?;
            }
        }
    }
    handles.extend(locks.into_iter().flatten());
    Ok((!handles.is_empty()).then_some(JavaProbeGuard { _handles: handles }))
}

#[cfg(not(windows))]
fn try_acquire_java_probe(java_dir: &Path) -> Result<Option<JavaProbeGuard>, LockError> {
    match try_acquire_java_install(java_dir).map_err(LockError::Failed)? {
        Some(guard) => Ok(Some(JavaProbeGuard { _local: guard })),
        None => Err(LockError::Busy),
    }
}

pub(crate) fn acquire_java_probe(
    java_dir: &Path,
    wait: Duration,
    check_cancel: impl Fn() -> Result<(), String>,
) -> Result<Option<JavaProbeGuard>, LockError> {
    let started = Instant::now();
    loop {
        check_cancel().map_err(LockError::Failed)?;
        match try_acquire_java_probe(java_dir) {
            Err(LockError::Busy) if started.elapsed() < wait => {
                std::thread::sleep(wait.saturating_sub(started.elapsed()).min(Duration::from_millis(50)));
            }
            result => {
                check_cancel().map_err(LockError::Failed)?;
                return result;
            }
        }
    }
}

fn probe_java_for_download(
    java_dir: &Path,
    major: u32,
    cancel_name: Option<&str>,
    wait: Duration,
) -> Result<bool, String> {
    let guard = match acquire_java_probe(java_dir, wait, || ensure_java_not_cancelled(cancel_name)) {
        Ok(guard) => guard,
        Err(LockError::Busy) if wait.is_zero() => None,
        Err(LockError::Busy) => return Err(JAVA_PROBE_BUSY_MESSAGE.to_string()),
        Err(LockError::Failed(error)) => return Err(error),
    };
    let Some(_guard) = guard else {
        return Ok(false);
    };
    reusable_java(&java_dir.join("bin/java.exe"), major, cancel_name)
}

fn reuse_java_and_clean_backup(
    java_dir: &Path, major: u32, cancel_name: Option<&str>, wait: Duration, sweep_staging: bool,
) -> Result<bool, String> {
    if !probe_java_for_download(java_dir, major, cancel_name, wait)? {
        return Ok(false);
    }
    cleanup_reused_java(java_dir, major, cancel_name, sweep_staging, || {
        reusable_java(&java_dir.join("bin/java.exe"), major, cancel_name)
    })
}

fn cleanup_reused_java(
    java_dir: &Path, major: u32, cancel_name: Option<&str>, sweep_staging: bool,
    recheck: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    let backup = java_backup_dir(java_dir, major);
    if sweep_staging || backup.try_exists().unwrap_or(false) {
        // 清理属尽力操作。只读目录或其他使用者持锁时，已经验证的运行库仍可复用。
        if let Ok(Some(_guard)) = try_acquire_java_install(java_dir) {
            #[cfg(windows)]
            if sweep_staging {
                cleanup_abandoned_java_staging(java_dir, major, cancel_name)?;
            }
            if check_runtime_directory(&backup).unwrap_or(false) {
                // 从读锁切换到写锁期间运行库可能已更换，删除备份前必须在写锁内再次验证。
                if !recheck()? {
                    return Ok(false);
                }
                ensure_java_not_cancelled(cancel_name)?;
                clean_java_backup(&backup);
            }
        }
    }
    ensure_java_not_cancelled(cancel_name)?;
    Ok(true)
}

fn reusable_java(path: &Path, major: u32, cancel_name: Option<&str>) -> Result<bool, String> {
    crate::java_detect::managed_java_matches_auto(path, major, &|| is_cancelled(cancel_name))
}

fn managed_java_game_dir(game_dir: &str) -> Result<PathBuf, String> {
    std::path::absolute(resolve_game_dir(game_dir))
        .map_err(|error| format!("解析 Java 游戏目录失败: {error}"))
}

fn ensure_java_not_cancelled(cancel_name: Option<&str>) -> Result<(), String> {
    if is_cancelled(cancel_name) {
        Err("用户取消下载".to_string())
    } else {
        Ok(())
    }
}

fn java_archive_root_prefix<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> Result<PathBuf, String> {
    let mut best: Option<PathBuf> = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|e| format!("读取 Java 压缩包条目失败: {}", e))?;
        let path = entry
            .enclosed_name()
            .ok_or_else(|| format!("Java 压缩包包含非法路径: {}", entry.name()))?;
        let components = path.components().collect::<Vec<_>>();
        if components.len() < 2 {
            continue;
        }
        let bin = components[components.len() - 2]
            .as_os_str()
            .to_string_lossy();
        let executable = components[components.len() - 1]
            .as_os_str()
            .to_string_lossy();
        if !bin.eq_ignore_ascii_case("bin") || !executable.eq_ignore_ascii_case("java.exe") {
            continue;
        }
        let root = components[..components.len() - 2]
            .iter()
            .collect::<PathBuf>();
        if best
            .as_ref()
            .is_none_or(|current| root.components().count() < current.components().count())
        {
            best = Some(root);
        }
    }
    best.ok_or_else(|| "Java 压缩包中找不到 bin/java.exe".to_string())
}

fn extract_java_archive<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    destination: &Path,
    cancel_name: Option<&str>,
    mut on_progress: impl FnMut(),
) -> Result<(), ArchiveCandidateError> {
    use ArchiveCandidateError::{Invalid, Local};
    validate_java_archive_limits(archive, JAVA_ARCHIVE_LIMITS).map_err(Invalid)?;
    let root_prefix = java_archive_root_prefix(archive).map_err(Invalid)?;
    let mut paths = ArchivePaths::default();
    let mut destinations = Vec::new();
    for index in 0..archive.len() {
        ensure_java_not_cancelled(cancel_name).map_err(Local)?;
        let entry = archive
            .by_index(index)
            .map_err(|error| Invalid(format!("读取 Java 压缩包条目失败: {error}")))?;
        let path = entry
            .enclosed_name()
            .ok_or_else(|| Invalid(format!("Java 压缩包包含非法路径: {}", entry.name())))?;
        let Ok(relative) = path.strip_prefix(&root_prefix) else {
            continue;
        };
        if relative.as_os_str().is_empty() {
            continue;
        }

        let out_path =
            paths.destination(destination, &relative.to_string_lossy(), entry.is_dir())?;
        destinations.push((index, out_path));
    }
    for (index, path) in destinations {
        ensure_java_not_cancelled(cancel_name).map_err(Local)?;
        let mut entry = archive
            .by_index(index)
            .map_err(|error| Invalid(format!("读取 Java 压缩包条目失败: {error}")))?;
        extract_archive_entry_with_progress(&mut entry, &path, cancel_name, &mut on_progress)?;
    }
    Ok(())
}

fn validate_java_archive_limits<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    limits: JavaArchiveLimits,
) -> Result<(), String> {
    if archive.len() > limits.max_entries {
        return Err(format!(
            "Java 压缩包条目过多: {}，上限 {}",
            archive.len(),
            limits.max_entries
        ));
    }

    let mut total = 0u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|e| format!("读取 Java 压缩包条目失败: {}", e))?;
        if entry.is_dir() {
            continue;
        }
        let size = entry.size();
        if size > limits.max_file_size {
            return Err(format!(
                "Java 压缩包单个文件过大: {} ({} bytes)",
                entry.name(),
                size
            ));
        }
        total = total
            .checked_add(size)
            .ok_or_else(|| "Java 压缩包总展开体积溢出".to_string())?;
        if total > limits.max_total_size {
            return Err(format!(
                "Java 压缩包总展开体积过大: {} bytes，上限 {} bytes",
                total, limits.max_total_size
            ));
        }
    }
    Ok(())
}

fn java_backup_dir(java_dir: &Path, major: u32) -> PathBuf {
    java_dir.with_file_name(format!(".jre-{}-backup", major))
}

fn rename_java_dir_with_retry(source: &Path, target: &Path) -> Result<(), String> {
    let started = Instant::now();
    loop {
        crate::downloader::fs::ensure_managed_path_safe(source)?;
        crate::downloader::fs::ensure_managed_path_safe(target)?;
        #[cfg(windows)]
        let moved = crate::windows_paths::move_path_to_vacant_name(source, target);
        #[cfg(not(windows))]
        let moved = std::fs::rename(source, target);
        let error = match moved {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        // 兼容没有锁文件的旧目录，等待仍在使用只读目录句柄的版本探测退出。
        let budget = if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) {
            Duration::from_secs(16)
        } else {
            Duration::from_secs(2)
        };
        if started.elapsed() >= budget {
            return Err(error.to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn check_runtime_directory(path: &Path) -> Result<bool, String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(format!("Java 运行库路径不是目录: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "检查 Java 运行库目录失败 {}: {error}",
            path.display()
        )),
    }
}

#[cfg(windows)]
fn cleanup_abandoned_java_staging(
    java_dir: &Path,
    major: u32,
    cancel_name: Option<&str>,
) -> Result<(), String> {
    let base = java_dir.parent().ok_or("Java 运行库缺少父目录")?;
    if !check_runtime_directory(base)? {
        return Ok(());
    }
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("[java] 无法扫描 Java 临时目录 {}: {error}", base.display());
            return Ok(());
        }
    };
    let prefix = format!(".jre-{major}-install-v2-");
    let parent = base.canonicalize().map_err(|error| {
        format!("解析 Java 暂存父目录失败 {}: {error}", base.display())
    })?;
    for entry in entries.flatten() {
        ensure_java_not_cancelled(cancel_name)?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        // v2 暂存只在同一个实际运行库写锁内创建。旧目录没有跨机器所有者信息，保留它。
        if suffix.len() != 32 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let staging = entry.path();
        if !check_runtime_directory(&staging).unwrap_or(false) {
            continue;
        }
        // 替换过程可能把可回滚的旧运行库留在 previous，始终保留这类目录。
        if !std::fs::symlink_metadata(staging.join("previous"))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        let Ok(resolved) = staging.canonicalize() else { continue };
        if resolved.parent() != Some(parent.as_path()) || resolved.file_name() != Some(name.as_os_str()) {
            continue;
        }
        ensure_java_not_cancelled(cancel_name)?;
        if let Err(error) = std::fs::remove_dir_all(&resolved) {
            eprintln!(
                "[java] 清理中断的 Java 下载 {} 失败: {error}",
                staging.display()
            );
        }
    }
    Ok(())
}

fn recover_java_backup(
    java_dir: &Path,
    major: u32,
    cancel_name: Option<&str>,
) -> Result<bool, String> {
    #[cfg(windows)]
    cleanup_abandoned_java_staging(java_dir, major, cancel_name)?;
    recover_java_backup_with(
        java_dir,
        major,
        || ensure_java_not_cancelled(cancel_name),
        |directory| reusable_java(&directory.join("bin/java.exe"), major, cancel_name),
    )
}

fn recover_java_backup_with(
    java_dir: &Path,
    major: u32,
    check_cancel: impl Fn() -> Result<(), String>,
    probe: impl Fn(&Path) -> Result<bool, String>,
) -> Result<bool, String> {
    let backup = java_backup_dir(java_dir, major);
    let has_current = check_runtime_directory(java_dir)?;
    let has_backup = check_runtime_directory(&backup)?;
    if !has_backup {
        return if has_current {
            probe(java_dir)
        } else {
            Ok(false)
        };
    }

    if !has_current {
        check_cancel()?;
        rename_java_dir_with_retry(&backup, java_dir)
            .map_err(|error| format!("恢复上次中断的 Java {major} 失败: {error}"))?;
        return probe(java_dir);
    }

    // 目标和备份同时存在时，先实际探测目标是否能作为对应版本的 Java 使用。
    if probe(java_dir)? {
        check_cancel()?;
        clean_java_backup(&backup);
        return Ok(true);
    }
    if !probe(&backup)? {
        return Ok(false);
    }

    check_cancel()?;
    let (displaced, staging) = move_previous_runtime(java_dir, &backup, major)?;
    if let Err(error) = rename_java_dir_with_retry(&backup, java_dir) {
        return Err(restore_previous_runtime(
            java_dir, &displaced, staging, error,
        ));
    }
    Ok(true)
}

fn move_previous_runtime(
    java_dir: &Path,
    backup: &Path,
    major: u32,
) -> Result<(PathBuf, Option<StagedJavaInstall>), String> {
    // 若已有上次保留的备份，将这次的旧目标放入独占目录，避免覆盖任一副本。
    let (displaced, staging) = if check_runtime_directory(backup)? {
        let base = java_dir.parent().ok_or("Java 运行库缺少父目录")?;
        let staging = StagedJavaInstall::create(base, major)?;
        (staging.path().join("previous"), Some(staging))
    } else {
        (backup.to_path_buf(), None)
    };
    rename_java_dir_with_retry(java_dir, &displaced)
        .map_err(|error| format!("备份现有 Java {major} 失败: {error}"))?;
    Ok((displaced, staging))
}

fn restore_previous_runtime(
    java_dir: &Path,
    previous: &Path,
    mut staging: Option<StagedJavaInstall>,
    error: String,
) -> String {
    match rename_java_dir_with_retry(previous, java_dir) {
        Ok(()) => format!("替换 Java 失败，已恢复旧版本: {error}"),
        Err(restore_error) => {
            if let Some(staging) = staging.as_mut() {
                staging.keep_on_drop = true;
            }
            format!(
                "替换 Java 失败: {error}；旧版本位于 {}，恢复失败: {restore_error}",
                previous.display()
            )
        }
    }
}

fn clean_java_backup(backup: &Path) {
    if let Err(error) = check_runtime_directory(backup).and_then(|exists| {
        if exists {
            std::fs::remove_dir_all(backup).map_err(|error| error.to_string())?;
        }
        Ok(())
    }) {
        eprintln!("[java] 清理旧 Java 备份失败 {}: {error}", backup.display());
    }
}

struct StagedJavaInstall {
    path: PathBuf,
    keep_on_drop: bool,
}

impl StagedJavaInstall {
    fn create(java_base: &Path, major: u32) -> Result<Self, String> {
        crate::downloader::fs::ensure_managed_path_safe(java_base)?;
        std::fs::create_dir_all(java_base).map_err(|e| e.to_string())?;
        for _ in 0..100 {
            let nonce = rand::random::<u128>();
            let path = java_base.join(format!(".jre-{major}-install-v2-{nonce:032x}"));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        keep_on_drop: false,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("创建 Java 临时目录失败: {}", error)),
            }
        }
        Err("无法创建唯一的 Java 临时目录".to_string())
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn commit(
        mut self,
        java_dir: &Path,
        relative_exe: &Path,
        major: u32,
        cancel_name: Option<&str>,
        progress: Option<&JavaProgress>,
    ) -> Result<PathBuf, String> {
        ensure_java_not_cancelled(cancel_name)?;
        let backup_dir = java_backup_dir(java_dir, major);
        let had_existing = check_runtime_directory(java_dir)?;
        check_runtime_directory(&backup_dir)?;
        if let (Some(task), Some(progress)) = (cancel_name, progress) {
            // 独立 Java 任务进入不可逆提交后拒绝取消，嵌套准备仍由外层任务管理取消。
            crate::instance::begin_install_commit(task)?;
            progress.emit(serde_json::json!({
                "stage": "committing",
                "detail": format!("正在提交 Java {major} 运行库...")
            }));
        } else {
            ensure_java_not_cancelled(cancel_name)?;
        }
        let previous = if had_existing {
            Some(move_previous_runtime(java_dir, &backup_dir, major)?)
        } else {
            None
        };
        if let Err(error) = rename_java_dir_with_retry(&self.path, java_dir) {
            if let Some((path, staging)) = previous {
                return Err(restore_previous_runtime(java_dir, &path, staging, error));
            }
            return Err(format!("安装 Java {major} 失败: {error}"));
        }

        self.keep_on_drop = true;
        clean_java_backup(&backup_dir);
        Ok(java_dir.join(relative_exe))
    }
}

impl Drop for StagedJavaInstall {
    fn drop(&mut self) {
        if !self.keep_on_drop && crate::downloader::fs::ensure_managed_path_safe(&self.path).is_ok()
        {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct JavaTaskRequest {
    id: String,
    major: u32,
    game_dir: String,
}

struct ActiveJavaTask {
    request: JavaTaskRequest,
    cancel_name: String,
}

#[derive(Default)]
struct JavaTasks {
    preparing: HashMap<JavaTaskRequest, bool>,
    active: HashMap<String, ActiveJavaTask>,
    cancelled_before_start: VecDeque<(JavaTaskRequest, Instant)>,
}

impl JavaTasks {
    fn prune_cancelled(&mut self) {
        self.cancelled_before_start
            .retain(|(_, at)| at.elapsed() < Duration::from_secs(300));
    }
}

fn java_tasks() -> &'static Mutex<JavaTasks> {
    static TASKS: OnceLock<Mutex<JavaTasks>> = OnceLock::new();
    TASKS.get_or_init(|| Mutex::new(JavaTasks::default()))
}

fn validate_java_task_id(task_id: &str) -> Result<(), String> {
    if task_id.is_empty()
        || task_id.len() > 128
        || !task_id.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err("Java 下载任务编号无效".to_string());
    }
    Ok(())
}

fn java_task_slot(game_dir: &str, major: u32) -> String {
    scoped_task_key(game_dir, &format!("java-runtime:{major}"))
}

struct JavaTaskPreparation(JavaTaskRequest);

impl JavaTaskPreparation {
    fn begin(major: u32, game_dir: String, id: String) -> Result<Self, String> {
        validate_java_task_id(&id)?;
        let request = JavaTaskRequest { id, major, game_dir };
        let mut tasks = java_tasks()
            .lock()
            .map_err(|_| "Java 下载任务状态锁已损坏".to_string())?;
        tasks.prune_cancelled();
        if tasks.cancelled_before_start.iter().any(|(key, _)| key == &request) {
            return Err("用户取消下载".to_string());
        }
        if tasks.preparing.contains_key(&request)
            || tasks.active.values().any(|task| task.request == request)
        {
            return Err("该 Java 下载任务已登记".to_string());
        }
        // 先用原始参数登记，网络盘路径解析未返回时同一请求也可取消。
        tasks.preparing.insert(request.clone(), false);
        Ok(Self(request))
    }

    fn ensure_active(&self) -> Result<(), String> {
        let tasks = java_tasks()
            .lock()
            .map_err(|_| "Java 下载任务状态锁已损坏".to_string())?;
        match tasks.preparing.get(&self.0) {
            Some(false) => Ok(()),
            _ => Err("用户取消下载".to_string()),
        }
    }

    fn register(self, game_dir: &str) -> Result<JavaTaskGuard, String> {
        let major = self.0.major;
        let slot = java_task_slot(game_dir, major);
        // 路径规范化可能访问共享盘，必须先算好两个键，再进入任务状态锁。
        let cancel_name = scoped_task_key(
            game_dir,
            &format!("java-runtime:{major}:{:032x}", rand::random::<u128>()),
        );
        let mut tasks = java_tasks()
            .lock()
            .map_err(|_| "Java 下载任务状态锁已损坏".to_string())?;
        if tasks.preparing.get(&self.0) != Some(&false) {
            return Err("用户取消下载".to_string());
        }
        if tasks.active.contains_key(&slot) {
            return Err(format!("该游戏目录已有 Java {major} 下载任务正在运行"));
        }
        // 取消查询与以下准备、下载状态交接共用任务锁。
        let cancel_flag = crate::instance::try_register_cancel(&cancel_name)?;
        tasks.preparing.remove(&self.0);
        tasks.active.insert(
            slot.clone(),
            ActiveJavaTask {
                request: self.0.clone(),
                cancel_name: cancel_name.clone(),
            },
        );
        Ok(JavaTaskGuard { slot, cancel_name, cancel_flag })
    }
}

impl Drop for JavaTaskPreparation {
    fn drop(&mut self) {
        if let Ok(mut tasks) = java_tasks().lock() {
            tasks.preparing.remove(&self.0);
        }
    }
}

struct JavaTaskGuard {
    slot: String,
    cancel_name: String,
    cancel_flag: Arc<AtomicBool>,
}

impl Drop for JavaTaskGuard {
    fn drop(&mut self) {
        if let Ok(mut tasks) = java_tasks().lock() {
            unregister_cancel(&self.cancel_name);
            tasks.active.remove(&self.slot);
        } else {
            unregister_cancel(&self.cancel_name);
        }
    }
}

#[tauri::command]
pub async fn download_java(
    app_handle: tauri::AppHandle,
    major: u32,
    game_dir: String,
    task_id: String,
) -> Result<String, String> {
    let preparation = JavaTaskPreparation::begin(major, game_dir, task_id)?;
    let (task, java_exe, game_dir, game_dir_identity, task_id, installed) =
        tokio::task::spawn_blocking(move || -> Result<_, String> {
            preparation.ensure_active()?;
            let game_dir = managed_java_game_dir(&preparation.0.game_dir)?;
            let java_dir = game_dir.join("runtime").join(format!("jre-{major}"));
            let java_exe = java_dir.join("bin").join("java.exe");
            let game_dir = game_dir.to_string_lossy().into_owned();
            let task_id = preparation.0.id.clone();
            let task = preparation.register(&game_dir)?;
            // 普通下载可在后台等写锁。Java 7 先区分安装中与确实缺失。
            let wait = if major == 7 { JAVA_PROBE_WAIT } else { Duration::ZERO };
            let installed =
                reuse_java_and_clean_backup(&java_dir, major, Some(&task.cancel_name), wait, true)?;
            let game_dir_identity = if installed || major == 7 {
                String::new()
            } else {
                crate::instance::normalized_game_dir_task_key(&game_dir)
            };
            ensure_java_not_cancelled(Some(&task.cancel_name))?;
            Ok((task, java_exe, game_dir, game_dir_identity, task_id, installed))
        })
        .await
        .map_err(|error| format!("Java 校验线程失败: {error}"))??;
    if installed {
        crate::instance::begin_install_commit(&task.cancel_name)?;
        return Ok(java_exe.to_string_lossy().into_owned());
    }
    if major == 7 {
        return Err(manual_java7_message());
    }
    let progress = JavaProgress {
        app_handle,
        major,
        game_dir,
        game_dir_identity,
        task_id,
    };
    std::thread::Builder::new()
        .name(format!("java-download-{major}"))
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                do_download_java(&progress, &task.cancel_name)
            }))
            .unwrap_or_else(|_| Err("Java 安装线程异常退出".to_string()));
            let cancel_flag = task.cancel_flag.clone();
            drop(task);
            let was_cancelled = cancel_flag.load(Ordering::Relaxed);
            let payload = match result {
                Ok(path) => serde_json::json!({ "success": true, "path": path }),
                Err(error) => {
                    eprintln!("[java] 下载失败: {error}");
                    serde_json::json!({ "success": false, "cancelled": was_cancelled, "error": error })
                }
            };
            progress.emit_event("java-download-done", payload);
        })
        .map_err(|error| format!("无法启动 Java 下载线程: {error}"))?;
    Ok("downloading".to_string())
}

#[tauri::command]
pub async fn cancel_java_download(
    major: u32,
    game_dir: String,
    task_id: String,
    before_start: Option<bool>,
) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        cancel_java_download_blocking(major, &game_dir, &task_id, before_start.unwrap_or(false))
    })
    .await
    .map_err(|error| format!("取消 Java 下载失败: {error}"))?
}

fn cancel_java_download_blocking(
    major: u32,
    game_dir: &str,
    task_id: &str,
    before_start: bool,
) -> Result<String, String> {
    validate_java_task_id(task_id)?;
    let request = JavaTaskRequest {
        id: task_id.to_owned(),
        major,
        game_dir: game_dir.to_owned(),
    };
    let candidates = {
        let mut tasks = java_tasks()
            .lock()
            .map_err(|_| "Java 下载任务状态锁已损坏".to_string())?;
        if let Some(cancelled) = tasks.preparing.get_mut(&request) {
            *cancelled = true;
            return Ok("cancelled".to_string());
        }
        let candidates: Vec<_> = tasks.active.iter()
            .filter(|(_, task)| task.request.major == major && task.request.id == task_id)
            .map(|(slot, task)| (slot.clone(), task.request.game_dir == game_dir, task.cancel_name.clone()))
            .collect();
        if before_start && candidates.is_empty() {
            // 两条 IPC 命令可能乱序。仅准备阶段允许预约取消，而且按请求编号隔离。
            tasks.prune_cancelled();
            tasks.cancelled_before_start.retain(|(key, _)| key != &request);
            if tasks.cancelled_before_start.len() >= 128 {
                tasks.cancelled_before_start.pop_front();
            }
            tasks.cancelled_before_start.push_back((request, Instant::now()));
            return Ok("cancelled".to_string());
        }
        candidates
    };
    if let Some((_, _, cancel_name)) = candidates.iter().find(|(_, exact, _)| *exact) {
        return crate::instance::cancel_install_task(cancel_name);
    }
    if !candidates.is_empty() {
        let game_dir = managed_java_game_dir(game_dir)?;
        let slot = java_task_slot(&game_dir.to_string_lossy(), major);
        if let Some((_, _, cancel_name)) = candidates.into_iter().find(|(key, _, _)| key == &slot) {
            return crate::instance::cancel_install_task(&cancel_name);
        }
    }
    Err("该 Java 下载任务已结束".to_string())
}

#[tauri::command]
pub async fn probe_managed_java(
    major: u32,
    game_dir: String,
    task_id: String,
) -> Result<Option<String>, String> {
    validate_java_task_id(&task_id)?;
    tokio::task::spawn_blocking(move || {
        let game_dir = managed_java_game_dir(&game_dir)?;
        let slot = java_task_slot(&game_dir.to_string_lossy(), major);
        let java_dir = game_dir.join("runtime").join(format!("jre-{major}"));
        if !check_runtime_directory(&java_dir)? {
            return Ok(None);
        }
        let active = || {
            java_tasks()
                .lock()
                .map(|tasks| tasks.active.contains_key(&slot))
                .map_err(|_| "Java 下载任务状态锁已损坏".to_string())
        };
        if active()? {
            return Ok(None);
        }
        let _guard = match try_acquire_java_probe(&java_dir) {
            Ok(Some(guard)) => guard,
            Ok(None) | Err(LockError::Busy) => return Ok(None),
            Err(LockError::Failed(error)) => return Err(error),
        };
        // 打开共享锁时可能已经登记新任务。持有读句柄期间发布动作不能越过校验。
        if active()? {
            return Ok(None);
        }
        let java_exe = java_dir.join("bin").join("java.exe");
        reusable_java(&java_exe, major, None)
            .map(|valid| valid.then(|| java_exe.to_string_lossy().into_owned()))
    })
    .await
    .map_err(|error| format!("Java 校验线程失败: {error}"))?
}

fn manual_java7_message() -> String {
    "这个版本需要 Java 7，请先手动安装 Java 7，或在版本设置里选择 Java 7 的 java.exe".to_string()
}

#[derive(Clone)]
struct JavaProgress {
    app_handle: tauri::AppHandle,
    major: u32,
    game_dir: String,
    game_dir_identity: String,
    task_id: String,
}

impl JavaProgress {
    fn emit(&self, payload: serde_json::Value) {
        self.emit_event("java-download-progress", payload);
    }

    fn emit_event(&self, event: &str, mut payload: serde_json::Value) {
        payload["major"] = serde_json::json!(self.major);
        payload["gameDir"] = serde_json::json!(self.game_dir);
        payload["gameDirIdentity"] = serde_json::json!(self.game_dir_identity);
        payload["taskId"] = serde_json::json!(self.task_id);
        let _ = self.app_handle.emit(event, payload);
    }
}

struct JavaArchiveReader<R, F> {
    file: R,
    on_progress: F,
}

impl<R: Read, F: Fn()> Read for JavaArchiveReader<R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.file.read(buffer)?;
        if count != 0 {
            (self.on_progress)();
        }
        Ok(count)
    }
}

impl<R: Seek, F> Seek for JavaArchiveReader<R, F> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(position)
    }
}

fn do_download_java(progress: &JavaProgress, cancel_name: &str) -> Result<String, String> {
    let major = progress.major;
    let java_base = Path::new(&progress.game_dir).join("runtime");
    let java_dir = java_base.join(format!("jre-{major}"));
    let relative_exe = Path::new("bin").join("java.exe");
    let java_exe = java_dir.join(&relative_exe);
    let _install_guard = acquire_java_install(&java_dir, Some(cancel_name), Some(progress))?;
    ensure_java_not_cancelled(Some(cancel_name))?;
    if recover_java_backup(&java_dir, major, Some(cancel_name))? {
        crate::instance::begin_install_commit(cancel_name)?;
        return Ok(java_exe.to_string_lossy().into_owned());
    }

    progress.emit(serde_json::json!({
        "stage": "downloading",
        "detail": format!("正在下载 Java {major} ...")
    }));
    let staged = prepare_java_runtime(&java_base, major, Some(cancel_name), Some(progress))?;
    let installed_exe = staged.commit(
        &java_dir,
        &relative_exe,
        major,
        Some(cancel_name),
        Some(progress),
    )?;
    let path = installed_exe.to_string_lossy().into_owned();
    eprintln!("[java] Java {} 安装完成: {}", major, path);
    Ok(path)
}

pub fn download_java_sync_cancelable(
    major: u32,
    game_dir: &str,
    cancel_name: Option<&str>,
) -> Result<String, String> {
    let game_dir = managed_java_game_dir(game_dir)?;
    let java_base = game_dir.join("runtime");
    let java_dir = java_base.join(format!("jre-{major}"));
    let relative_exe = Path::new("bin").join("java.exe");
    let java_exe = java_dir.join(&relative_exe);

    if reuse_java_and_clean_backup(&java_dir, major, cancel_name, Duration::ZERO, false)? {
        return Ok(java_exe.to_string_lossy().into_owned());
    }
    let _install_guard = acquire_java_install(&java_dir, cancel_name, None)?;
    ensure_java_not_cancelled(cancel_name)?;
    if recover_java_backup(&java_dir, major, cancel_name)? {
        return Ok(java_exe.to_string_lossy().into_owned());
    }
    if major == 7 {
        return Err(manual_java7_message());
    }
    let staged = prepare_java_runtime(&java_base, major, cancel_name, None)?;
    let installed_exe = staged.commit(&java_dir, &relative_exe, major, cancel_name, None)?;
    ensure_java_not_cancelled(cancel_name)?;
    Ok(installed_exe.to_string_lossy().into_owned())
}

fn is_cancelled(cancel_name: Option<&str>) -> bool {
    cancel_name.is_some_and(crate::instance::is_cancelled)
}

struct AdoptiumJavaPackage {
    url: String,
    filename: String,
    sha256: String,
    size: u64,
    image_type: &'static str,
}

fn official_java_package(
    major: u32,
    cancel_name: Option<&str>,
) -> Result<AdoptiumJavaPackage, String> {
    let url = format!(
        "https://api.adoptium.net/v3/assets/latest/{major}/hotspot?architecture=x64&image_type=jre&os=windows&vendor=eclipse"
    );
    let package = crate::installer::fetch_install_bytes(
        &url,
        cancel_name,
        Duration::from_secs(25),
        2 * 1024 * 1024,
    )
    .map_err(|error| format!("获取 Java {major} 官方发行信息失败: {error}"))
    .and_then(|bytes| parse_adoptium_package(&bytes));
    match package {
        Err(_) if major == 16 => {
            // 获取 Java 16 的 Windows x64 JRE 失败时，回退到固定版本的 JDK 并校验官方 SHA-256。
            ensure_java_not_cancelled(cancel_name)?;
            let filename = "OpenJDK16U-jdk_x64_windows_hotspot_16.0.2_7.zip";
            Ok(AdoptiumJavaPackage {
                url: format!("https://github.com/adoptium/temurin16-binaries/releases/download/jdk-16.0.2%2B7/{filename}"),
                filename: filename.to_string(),
                sha256: "40191ffbafd8a6f9559352d8de31e8d22a56822fb41bbcf45f34e3fd3afa5f9e".to_string(),
                size: 203_448_494,
                image_type: "jdk",
            })
        }
        result => result,
    }
}

fn parse_adoptium_package(bytes: &[u8]) -> Result<AdoptiumJavaPackage, String> {
    let releases: Vec<serde_json::Value> = serde_json::from_slice(bytes)
        .map_err(|error| format!("解析 Adoptium 发行信息失败: {error}"))?;
    releases
        .iter()
        .filter_map(|release| {
            let binary = &release["binary"];
            if binary["architecture"].as_str() != Some("x64")
                || binary["os"].as_str() != Some("windows")
                || binary["image_type"].as_str() != Some("jre")
            {
                return None;
            }
            let package = &binary["package"];
            let url = reqwest::Url::parse(package["link"].as_str()?).ok()?;
            let filename = package["name"].as_str()?;
            let sha256 = package["checksum"].as_str()?;
            let size = package["size"].as_u64()?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || !filename.ends_with(".zip")
                || !filename.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+')
                })
                || sha256.len() != 64
                || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                || !(1..=MAX_JAVA_ARCHIVE_FILE_SIZE).contains(&size)
            {
                return None;
            }
            Some(AdoptiumJavaPackage {
                url: url.into(),
                filename: filename.to_string(),
                sha256: sha256.to_string(),
                size,
                image_type: "jre",
            })
        })
        .next()
        .ok_or_else(|| "Adoptium 未提供带 SHA-256 的 Windows x64 JRE 压缩包".to_string())
}

fn prepare_java_runtime(
    java_base: &Path,
    major: u32,
    cancel_name: Option<&str>,
    progress: Option<&JavaProgress>,
) -> Result<StagedJavaInstall, String> {
    use ArchiveCandidateError::{Invalid, Local};
    ensure_java_not_cancelled(cancel_name)?;
    let package = official_java_package(major, cancel_name)?;
    let mirror = format!(
        "https://mirrors.tuna.tsinghua.edu.cn/Adoptium/{major}/{}/x64/windows/{}",
        package.image_type,
        urlencoding::encode(&package.filename)
    );
    let candidates = vec![
        DownloadCandidate::labeled(mirror, "镜像"),
        DownloadCandidate::labeled(&package.url, "官方"),
    ];

    let mut options = DownloadEngineOptions::default();
    options.max_active_files = 1;
    options.max_connections_per_file = 16;
    let pool = crate::instance::install_download_pool(
        cancel_name.unwrap_or("java-runtime"),
        options.max_global_connections,
    );
    let manager = DownloadManager::with_options_and_pool(options, pool)?;
    let _registration =
        cancel_name.map(|name| crate::instance::register_download_manager(name, &manager));

    let attempt = |candidate: DownloadCandidate, retry: Option<Box<DownloadRequest>>, alternate_source_available| {
        let download = StagedJavaInstall::create(java_base, major).map_err(Local)?;
        let zip_path = download.path().join("java.zip");
        let source = candidate
            .label
            .clone()
            .unwrap_or_else(|| "下载源".to_string());
        let callback_progress = progress.cloned();
        let callback_source = source.clone();
        let mut request = retry.map(|request| *request).unwrap_or_else(|| {
            DownloadRequest::new(format!("java-runtime-{major}"), vec![candidate], &zip_path)
                .with_expected_size(package.size)
                .without_resume()
        });
        // 重试沿用来源状态，每次使用新暂存目录。
        request.dest = zip_path.clone();
        let request = request.with_alternate_source(alternate_source_available);
        manager
            .download_one_with_source_wait(request, false, move |event| {
                let (Some(progress), DownloadEvent::Progress(info)) = (&callback_progress, event)
                else {
                    return;
                };
                let total = info.total.unwrap_or(0);
                let detail = if total > 0 {
                    let percent = (info.downloaded as f64 / total as f64 * 100.0).round() as u64;
                    format!("{callback_source}下载 Java {major} {}%", percent.min(100))
                } else {
                    format!(
                        "{callback_source}下载 Java {major} {:.1} MB",
                        info.downloaded as f64 / 1048576.0
                    )
                };
                progress.emit(serde_json::json!({
                    "stage": "downloading", "source": callback_source,
                    "downloaded": info.downloaded, "total": total, "detail": detail
                }));
            })
            .map_err(archive_download_error)?;

        // 同一个只读句柄贯穿摘要校验和解包，原路径在校验后不能替换或写入。
        ensure_java_not_cancelled(cancel_name).map_err(Local)?;
        let mut file = crate::downloader::fs::open_stable_read(&zip_path).map_err(Local)?;
        let bytes = file.metadata().map_err(|error| Local(error.to_string()))?.len();
        if bytes != package.size {
            return Err(Invalid("Java 压缩包大小与发行信息不一致".to_string()));
        }
        let last_report = std::cell::Cell::new(Instant::now());
        let report = |phase: &str, force: bool| {
            // 只在实际读取、写入或切换阶段时报告，不能掩盖共享盘彻底卡住。
            if let Some(progress) = progress.filter(|_| {
                force || last_report.get().elapsed() >= Duration::from_secs(15)
            }) {
                progress.emit(serde_json::json!({
                    "stage": "extracting", "source": source,
                    "detail": format!("正在{phase}{source}提供的 Java {major}...")
                }));
                last_report.set(Instant::now());
            }
        };
        report("校验", true);
        let cancel = cancel_name.and_then(crate::instance::install_cancel_flag);
        let digest = crate::downloader::fs::hash_reader_sha256(
            &mut JavaArchiveReader {
                file: &mut file,
                on_progress: || report("校验", false),
            },
            cancel.as_deref(),
        );
        ensure_java_not_cancelled(cancel_name).map_err(Local)?;
        let digest = digest.map_err(|error| Local(format!("读取 Java 压缩包摘要失败: {error}")))?;
        if !digest.eq_ignore_ascii_case(&package.sha256) {
            return Err(Invalid(
                "Java 压缩包与 Adoptium 官方 SHA-256 不匹配".to_string(),
            ));
        }

        report("解压并验证", true);
        ensure_java_not_cancelled(cancel_name).map_err(Local)?;
        file.seek(SeekFrom::Start(0)).map_err(|error| Local(error.to_string()))?;
        let extraction_progress = || report("解压并验证", false);
        let mut archive = zip::ZipArchive::new(JavaArchiveReader {
            file,
            on_progress: extraction_progress,
        })
        .map_err(|error| Invalid(format!("读取 Java 压缩包失败: {error}")))?;
        let staged = StagedJavaInstall::create(java_base, major).map_err(Local)?;
        extract_java_archive(&mut archive, staged.path(), cancel_name, extraction_progress)?;
        let executable = staged.path().join("bin").join("java.exe");
        let is_valid = reusable_java(&executable, major, cancel_name).map_err(Local)?;
        if !is_valid {
            return Err(Invalid(format!(
                "下载的 Java 无效，需要 64 位 Java {major}"
            )));
        }
        Ok(staged)
    };
    try_archive_candidates_with_wait(
        candidates,
        cancel_name,
        || {
            if let Some(progress) = progress {
                progress.emit(serde_json::json!({
                    "stage": "waiting",
                    "detail": format!("Java {major} 下载源繁忙，正在等待恢复...")
                }));
            }
        },
        attempt,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        java_archive_root_prefix, java_backup_dir, parse_adoptium_package, recover_java_backup,
        validate_java_archive_limits, JavaArchiveLimits, StagedJavaInstall,
    };
    use crate::instance::resolve_game_dir;
    use std::io::{Cursor, Write};

    #[cfg(windows)]
    #[test]
    fn 独立文件句柄持锁时受管运行库探测跳过更新中的目录() {
        let fixture = JavaInstallLockTestDir::new();
        let java_dir = fixture.0.join("runtime").join("jre-21");
        let path = super::java_install_lock_path(&java_dir);
        crate::downloader::fs::prepare_parent(&path).unwrap();
        let owner = crate::transaction_lock::try_open_process_lock(&path).unwrap();
        assert!(super::try_acquire_java_install(&java_dir).unwrap().is_none());
        assert!(matches!(
            super::try_acquire_java_probe(&java_dir),
            Err(super::LockError::Busy)
        ));
        drop(owner);
        let first = super::try_acquire_java_probe(&java_dir).unwrap().unwrap();
        let second = super::try_acquire_java_probe(&java_dir).unwrap().unwrap();
        assert!(super::try_acquire_java_install(&java_dir).unwrap().is_none());
        drop(first);
        assert!(super::try_acquire_java_install(&java_dir).unwrap().is_none());
        drop(second);
        assert!(super::try_acquire_java_install(&java_dir).unwrap().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn 无旧锁文件时只读探测不会创建锁文件并保护运行库目录() {
        let fixture = JavaInstallLockTestDir::new();
        let java_dir = fixture.0.join("runtime").join("jre-21");
        std::fs::create_dir_all(&java_dir).unwrap();
        let path = super::java_install_lock_path(&java_dir);
        let first = super::try_acquire_java_probe(&java_dir).unwrap().unwrap();
        let second = super::try_acquire_java_probe(&java_dir).unwrap().unwrap();
        assert!(!path.exists());
        let target = java_dir.with_file_name("retired");
        assert!(crate::windows_paths::move_path_to_vacant_name(&java_dir, &target).is_err());
        drop(first);
        drop(second);
        crate::windows_paths::move_path_to_vacant_name(&java_dir, &target).unwrap();
    }
    #[test]
    fn java_取消只影响对应代且独立于实例安装() {
        let fixture = JavaInstallLockTestDir::new();
        let game_dir = fixture.0.to_string_lossy().into_owned();
        let version = super::scoped_task_key(&game_dir, "java-21");
        let version_flag = crate::instance::try_register_cancel(&version).unwrap();

        let register = |id: &str| {
            super::JavaTaskPreparation::begin(21, game_dir.clone(), id.to_string())
                .and_then(|preparation| preparation.register(&game_dir))
        };
        let first = register("first").unwrap();
        assert!(register("retry").is_err());
        drop(first);
        let retry = register("retry").unwrap();

        assert!(super::cancel_java_download_blocking(21, &game_dir, "first", false).is_err());
        assert!(!retry.cancel_flag.load(super::Ordering::Relaxed));
        super::cancel_java_download_blocking(21, &game_dir, "retry", false).unwrap();
        assert!(retry.cancel_flag.load(super::Ordering::Relaxed));
        assert!(!version_flag.load(super::Ordering::Relaxed));
        crate::instance::unregister_cancel(&version);
    }

    #[test]
    fn 早到取消阻止同次准备任务继续登记() {
        let fixture = JavaInstallLockTestDir::new();
        let game_dir = fixture.0.to_string_lossy().into_owned();
        let prepare = |id: &str| {
            super::JavaTaskPreparation::begin(21, game_dir.clone(), id.to_string())
        };

        super::cancel_java_download_blocking(21, &game_dir, "before", true).unwrap();
        assert_eq!(prepare("before").err().as_deref(), Some("用户取消下载"));

        let pending = prepare("pending").unwrap();
        super::cancel_java_download_blocking(21, &game_dir, "pending", true).unwrap();
        assert!(pending.ensure_active().is_err());
        assert_eq!(pending.register(&game_dir).err().as_deref(), Some("用户取消下载"));
        let next = prepare("next").unwrap().register(&game_dir).unwrap();
        assert!(!next.cancel_flag.load(super::Ordering::Relaxed));
    }

    #[test]
    fn 忙碌时轮询尝试不会解除运行库锁() {
        let fixture = JavaInstallLockTestDir::new();
        let java_dir = fixture.0.join("runtime").join("jre-21");
        let install = super::acquire_java_install(&java_dir, None, None).unwrap();
        assert!(super::try_acquire_java_install(&java_dir)
            .unwrap()
            .is_none());
        assert!(super::try_acquire_java_install(&java_dir)
            .unwrap()
            .is_none());
        drop(install);
        assert!(super::try_acquire_java_install(&java_dir)
            .unwrap()
            .is_some());
    }

    #[test]
    fn 已取消的等待任务不会在共享运行库锁释放后重新成功() {
        let fixture = JavaInstallLockTestDir::new();
        let java_dir = fixture.0.join("runtime").join("jre-21");
        let other_install = super::acquire_java_install(&java_dir, None, None).unwrap();
        let task = format!("java-cancel-after-lock-{:016x}", rand::random::<u64>());
        crate::instance::try_register_cancel(&task).unwrap();
        crate::instance::cancel_install_task(&task).unwrap();
        drop(other_install);
        let result = super::acquire_java_install(&java_dir, Some(&task), None);
        let reuse = super::reusable_java(&java_dir.join("bin/java.exe"), 21, Some(&task));
        crate::instance::unregister_cancel(&task);
        assert!(result.err().unwrap().contains("取消"));
        assert!(reuse.unwrap_err().contains("取消"));
        assert!(super::acquire_java_install(&java_dir, None, None).is_ok());
    }

    struct JavaInstallLockTestDir(std::path::PathBuf);

    impl JavaInstallLockTestDir {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "oaoi-java-install-lock-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for JavaInstallLockTestDir {
        fn drop(&mut self) {
            let root = self.0.canonicalize().unwrap();
            // 只清理本测试创建的独立临时目录，不能沿计算错误的路径递归删除。
            assert_eq!(
                root.parent(),
                Some(std::env::temp_dir().canonicalize().unwrap().as_path())
            );
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-java-install-lock-"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    fn assert_java_install_waits(guard: super::JavaInstallGuard, alias: std::path::PathBuf) {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        use std::time::Duration;
        let (started_tx, started_rx) = channel();
        let (finished_tx, finished_rx) = channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = super::acquire_java_install(&alias, None, None);
            let _ = finished_tx.send(result.is_ok());
            result.map(drop)
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let before_release = finished_rx.recv_timeout(Duration::from_millis(150));
        drop(guard);
        let acquired = match &before_release {
            Ok(acquired) => *acquired,
            Err(RecvTimeoutError::Timeout) => {
                finished_rx.recv_timeout(Duration::from_secs(2)).unwrap()
            }
            Err(error) => panic!("等待安装锁的线程异常退出: {error}"),
        };
        worker.join().unwrap().unwrap();
        assert!(matches!(before_release, Err(RecvTimeoutError::Timeout)));
        assert!(acquired);
    }

    #[test]
    fn java安装锁在目录创建前后及点路径间保持互斥() {
        let root = JavaInstallLockTestDir::new();
        let java_dir = root.0.join("runtime").join("jre-17");
        let guard = super::acquire_java_install(&java_dir, None, None).unwrap();
        std::fs::create_dir_all(&java_dir).unwrap();
        let alias = root.0.join(".").join("runtime").join("jre-17");
        assert_eq!(
            java_dir.canonicalize().unwrap(),
            alias.canonicalize().unwrap()
        );
        assert_java_install_waits(guard, alias);
    }

    #[cfg(windows)]
    #[test]
    fn windows_java安装锁合并unicode大小写与扩展路径() {
        let root = JavaInstallLockTestDir::new();
        let java_dir = root.0.join("Ä目录").join("runtime").join("jre-21");
        std::fs::create_dir_all(&java_dir).unwrap();
        let aliases = [
            root.0.join("ä目录").join("runtime").join("jre-21"),
            java_dir.canonicalize().unwrap(),
        ];
        for alias in aliases {
            assert_eq!(
                java_dir.canonicalize().unwrap(),
                alias.canonicalize().unwrap()
            );
            let guard = super::acquire_java_install(&java_dir, None, None).unwrap();
            assert_java_install_waits(guard, alias);
        }
    }

    #[test]
    fn java安装锁合并相对与绝对路径() {
        let root = std::path::PathBuf::from(format!(
            "oaoi-java-lock-relative-{:016x}", rand::random::<u64>()
        ));
        let current = std::env::current_dir().unwrap();
        let absolute_root = current.join(&root);
        std::fs::create_dir(&absolute_root).unwrap();
        let relative = root.join("runtime").join("jre-8");
        let absolute = current.join(&relative);
        let guard = super::acquire_java_install(&relative, None, None).unwrap();
        assert_java_install_waits(guard, absolute.clone());
        #[cfg(windows)]
        {
            let key = crate::instance::normalized_path_task_key(&absolute);
            std::fs::remove_file(super::java_install_lock_path(&absolute)).unwrap();
            std::fs::remove_file(super::legacy_java_install_lock_path(&absolute, &key)).unwrap();
            std::fs::remove_dir(absolute.parent().unwrap()).unwrap();
        }
        std::fs::remove_dir(&absolute_root).unwrap();
    }

    #[test]
    fn java安装锁允许不同目录和主版本并行() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let root = JavaInstallLockTestDir::new();
        let first = root.0.join("one").join("runtime").join("jre-17");
        let other_major = root.0.join("one").join("runtime").join("jre-21");
        let other_root = root.0.join("two").join("runtime").join("jre-17");
        let guard = super::acquire_java_install(&first, None, None).unwrap();
        let (finished_tx, finished_rx) = channel();
        let workers = [other_major, other_root]
            .into_iter()
            .map(|path| {
                let finished_tx = finished_tx.clone();
                std::thread::spawn(move || {
                    let _guard = super::acquire_java_install(&path, None, None).unwrap();
                    finished_tx.send(()).unwrap();
                })
            })
            .collect::<Vec<_>>();
        drop(finished_tx);
        let concurrent = finished_rx.recv_timeout(Duration::from_secs(2)).is_ok()
            && finished_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        drop(guard);
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(concurrent, "不同运行库不能被合并为同一把安装锁");
    }

    #[test]
    fn java_runtime_path_matches_resolved_minecraft_directory() {
        let input = std::path::PathBuf::from(r"C:\Games\OAOI");
        let resolved = resolve_game_dir(&input.to_string_lossy());
        assert_eq!(
            resolved
                .join("runtime")
                .join("jre-21")
                .join("bin")
                .join("java.exe"),
            std::path::PathBuf::from(r"C:\Games\OAOI\.minecraft\runtime\jre-21\bin\java.exe")
        );
    }

    #[test]
    fn java_发行信息必须包含可验证的_windows_x64_jre() {
        let mut releases = serde_json::json!([{
            "binary": {
                "architecture": "x64",
                "os": "windows",
                "image_type": "jre",
                "package": {
                    "link": "https://example.invalid/runtime.zip",
                    "name": "OpenJDK17U-jre_x64_windows_hotspot.zip",
                    "size": 100,
                    "checksum": "a".repeat(64)
                }
            }
        }]);
        let package = parse_adoptium_package(&serde_json::to_vec(&releases).unwrap()).unwrap();
        assert_eq!(package.sha256, "a".repeat(64));
        releases[0]["binary"]["package"]["checksum"] = serde_json::Value::Null;
        assert!(parse_adoptium_package(&serde_json::to_vec(&releases).unwrap()).is_err());
    }

    #[test]
    fn java_zip根目录不依赖第一个条目() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("README.txt", options).unwrap();
        writer.write_all(b"metadata").unwrap();
        writer
            .start_file("jdk-21.0.1/bin/java.exe", options)
            .unwrap();
        writer.write_all(b"java").unwrap();
        let cursor = writer.finish().unwrap();
        let mut archive = zip::ZipArchive::new(cursor).unwrap();

        assert_eq!(
            java_archive_root_prefix(&mut archive).unwrap(),
            std::path::PathBuf::from("jdk-21.0.1")
        );
    }

    #[test]
    fn java_zip拒绝超出条目和展开体积限制() {
        let cursor = Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("jdk/bin/java.exe", options).unwrap();
        writer.write_all(b"java").unwrap();
        writer.start_file("jdk/lib/modules", options).unwrap();
        writer.write_all(b"modules").unwrap();
        let cursor = writer.finish().unwrap();
        let mut archive = zip::ZipArchive::new(cursor).unwrap();

        let too_many = JavaArchiveLimits {
            max_entries: 1,
            max_file_size: 32,
            max_total_size: 64,
        };
        assert!(validate_java_archive_limits(&mut archive, too_many)
            .unwrap_err()
            .contains("条目过多"));

        let file_too_large = JavaArchiveLimits {
            max_entries: 8,
            max_file_size: 3,
            max_total_size: 64,
        };
        assert!(validate_java_archive_limits(&mut archive, file_too_large)
            .unwrap_err()
            .contains("单个文件过大"));

        let total_too_large = JavaArchiveLimits {
            max_entries: 8,
            max_file_size: 16,
            max_total_size: 8,
        };
        assert!(validate_java_archive_limits(&mut archive, total_too_large)
            .unwrap_err()
            .contains("总展开体积过大"));
    }

    #[test]
    fn staged_cleanup_keeps_existing_runtime() {
        let root = std::env::temp_dir().join(format!(
            "oaoi_java_stage_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let runtime = root.join("runtime");
        let existing = runtime.join("jre-17");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("keep.txt"), b"old").unwrap();

        let staged = StagedJavaInstall::create(&runtime, 17).unwrap();
        let staged_path = staged.path().to_path_buf();
        std::fs::write(staged.path().join("partial.txt"), b"partial").unwrap();
        drop(staged);

        assert!(existing.join("keep.txt").is_file());
        assert!(!staged_path.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_java恢复拒绝联接路径且保留外部备份() {
        use std::os::windows::process::CommandExt;
        let temp = std::env::temp_dir();
        let root = temp.join(format!(
            "oaoi_java_junction_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let outside = root.join("outside");
        let outside_java = outside.join("jre-21");
        let outside_backup = outside.join(".jre-21-backup");
        std::fs::create_dir_all(&outside_java).unwrap();
        std::fs::create_dir(&outside_backup).unwrap();
        let marker = outside_backup.join("keep.txt");
        std::fs::write(&marker, b"backup").unwrap();
        let runtime = root.join("runtime");
        let make_junction = |link: &std::path::Path, target: &std::path::Path| {
            let output = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .creation_flags(0x08000000)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "创建测试目录联接失败: {:?}",
                output
            );
        };
        make_junction(&runtime, &outside);
        let java_dir = runtime.join("jre-21");

        assert!(
            super::reusable_java(&java_dir.join("bin/java.exe"), 21, None)
                .unwrap_err()
                .contains("重解析点")
        );
        assert!(recover_java_backup(&java_dir, 21, None)
            .unwrap_err()
            .contains("重解析点"));
        assert_eq!(std::fs::read(&marker).unwrap(), b"backup");
        std::fs::remove_dir(&outside_java).unwrap();
        assert!(recover_java_backup(&java_dir, 21, None).is_err());
        assert!(!outside_java.exists());
        assert_eq!(std::fs::read(&marker).unwrap(), b"backup");
        std::fs::remove_dir(&runtime).unwrap();

        std::fs::create_dir(&runtime).unwrap();
        let backup_dir = java_backup_dir(&java_dir, 21);
        make_junction(&backup_dir, &outside_backup);
        assert!(recover_java_backup(&java_dir, 21, None).is_err());
        assert!(!java_dir.exists());
        assert_eq!(std::fs::read(&marker).unwrap(), b"backup");
        std::fs::remove_dir(&backup_dir).unwrap();

        let canonical_root = root.canonicalize().unwrap();
        assert_eq!(
            canonical_root.parent(),
            Some(temp.canonicalize().unwrap().as_path())
        );
        assert!(canonical_root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("oaoi_java_junction_test_"));
        std::fs::remove_dir_all(canonical_root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 只回收受公共锁管理且无备份的同版本暂存目录() {
        let root = JavaInstallLockTestDir::new();
        let base = &root.0;
        let abandoned = base.join(format!(".jre-21-install-v2-{:032x}", 1));
        let retained = base.join(format!(".jre-21-install-v2-{:032x}", 2));
        let another_version = base.join(format!(".jre-17-install-v2-{:032x}", 1));
        let active = base.join(format!(".jre-21-install-{}-1-0", u32::MAX));
        let unrelated = base.join(".jre-21-install-v2-example");
        for directory in [
            abandoned.clone(),
            retained.join("previous"),
            another_version.clone(),
            active.clone(),
            unrelated.clone(),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let java_dir = base.join("jre-21");
        let guard = super::acquire_java_install(&java_dir, None, None).unwrap();
        super::cleanup_abandoned_java_staging(&java_dir, 21, None).unwrap();
        assert!(!abandoned.exists());
        assert!(retained.is_dir());
        assert!(another_version.is_dir());
        assert!(active.is_dir());
        assert!(unrelated.is_dir());
        drop(guard);
    }

    #[cfg(windows)]
    #[test]
    fn 盘符和真实_unc_路径互斥且旧路径锁仍生效() {
        let root = JavaInstallLockTestDir::new();
        let local = root.0.join("jre-17");
        let Some(remote) = crate::windows_paths::test_support::unc_alias(&root.0) else {
            return;
        };
        let remote = remote.join("jre-17");
        let guard = super::try_acquire_java_install(&local).unwrap().unwrap();
        assert!(super::try_acquire_java_install(&remote).unwrap().is_none());
        assert!(matches!(super::try_acquire_java_probe(&remote), Err(super::LockError::Busy)));
        drop(guard);
        let guard = super::try_acquire_java_install(&remote).unwrap().unwrap();
        assert!(super::try_acquire_java_install(&local).unwrap().is_none());
        drop(guard);
        let key = crate::instance::normalized_path_task_key(&local);
        let legacy = super::legacy_java_install_lock_path(&local, &key);
        let guard = crate::transaction_lock::try_open_process_lock(&legacy).unwrap();
        assert!(super::try_acquire_java_install(&local).unwrap().is_none());
        assert!(matches!(super::try_acquire_java_probe(&local), Err(super::LockError::Busy)));
        drop(guard);
        assert!(super::try_acquire_java_install(&local).unwrap().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn 复用运行库先保留被占用的备份再于下次回收() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = JavaInstallLockTestDir::new();
        let java_dir = root.0.join("jre-17");
        let backup = java_backup_dir(&java_dir, 17);
        std::fs::create_dir_all(&java_dir).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        let old_file = backup.join("java.dll");
        std::fs::write(&old_file, b"old").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&old_file).unwrap();
        assert!(super::cleanup_reused_java(&java_dir, 17, None, false, || Ok(true)).unwrap());
        assert!(old_file.is_file());
        drop(held);
        assert!(!super::cleanup_reused_java(&java_dir, 17, None, false, || Ok(false)).unwrap());
        assert!(old_file.is_file());
        assert!(super::cleanup_reused_java(&java_dir, 17, None, false, || Ok(true)).unwrap());
        assert!(!backup.exists());
        assert!(java_dir.is_dir());
    }

    #[test]
    fn java恢复仅在正式版本可用时才清理旧备份() {
        let root = std::env::temp_dir().join(format!(
            "oaoi-java-recovery-{:032x}",
            rand::random::<u128>()
        ));
        let java_dir = root.join("jre-21");
        let backup = java_backup_dir(&java_dir, 21);
        std::fs::create_dir_all(&java_dir).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(java_dir.join("proof"), b"current").unwrap();
        std::fs::write(backup.join("proof"), b"previous").unwrap();

        assert!(!super::recover_java_backup_with(&java_dir, 21, || Ok(()), |_| Ok(false)).unwrap());
        assert_eq!(std::fs::read(backup.join("proof")).unwrap(), b"previous");
        let probe =
            |path: &std::path::Path| Ok(std::fs::read(path.join("proof")).unwrap() == b"previous");
        assert!(super::recover_java_backup_with(&java_dir, 21, || Ok(()), probe).unwrap());
        assert_eq!(std::fs::read(java_dir.join("proof")).unwrap(), b"previous");
        assert!(!backup.exists());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_file(java_dir.join("proof")).unwrap();
        std::fs::remove_dir(&java_dir).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn interrupted_java_swap_restores_backup() {
        let root = std::env::temp_dir().join(format!(
            "oaoi_java_recovery_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let java_dir = root.join("runtime").join("jre-17");
        let backup_dir = java_backup_dir(&java_dir, 17);
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("keep.txt"), b"old").unwrap();

        recover_java_backup(&java_dir, 17, None).unwrap();

        assert!(java_dir.join("keep.txt").is_file());
        assert!(!backup_dir.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
