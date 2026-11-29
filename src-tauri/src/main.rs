#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use oaoi_lib::update_state::{update_file_exists, PendingUpdate};
#[cfg(windows)]
use oaoi_lib::update_state::PendingUpdateReadError;

#[cfg(windows)]
mod windows_paths;

#[cfg(windows)]
const UPDATE_RECOVERY_SUFFIX: &str = ".oaoi_update_recovery.exe";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(windows)]
    if args.get(1).map(|s| s.as_str()) == Some("--update-restart-broker") {
        let _ = oaoi_lib::update_restart::run_broker(&args);
        return;
    }
    if args.get(1).map(|s| s.as_str()) == Some("--apply-update") {
        if let Err(error) = apply_update(&args) {
            #[cfg(windows)]
            if std::env::var_os("OAOI_UPDATE_EXPECT_HELPER_HANDOFF").is_some() {
                // 交接预检错误由仍在运行的父窗口显示。
                if let Err(report_error) = report_update_handoff_failure(&args, &error) {
                    eprintln!("[update] {report_error}");
                }
                return;
            }
            show_update_error(&error);
        }
        return;
    }

    #[cfg(windows)]
    let executable = std::env::current_exe().ok();
    #[cfg(windows)]
    if let Some((recovery, target)) = executable
        .as_deref()
        .and_then(|path| recovery_target(path).map(|target| (path, target)))
    {
        if let Err(error) = recover_update_from_launcher(recovery, &target) {
            show_update_error(&error);
        }
        return;
    }

    #[cfg(windows)]
    let helper_launch = oaoi_lib::is_update_health_launch();
    #[cfg(windows)]
    let startup_gate = if helper_launch {
        // 只有更新助手启动的新进程需要在交接期间取得单实例锁并确认健康。
        None
    } else {
        match UpdateHandoffGate::acquire(UPDATE_HANDOFF_MUTEX, 250) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => {
                show_update_message(
                    "oaoi 正在启动或更新",
                    "请等待启动或更新完成，启动器会自动打开。",
                    0x40,
                );
                return;
            }
            Err(error) => {
                eprintln!("[update] 无法检查启动交接状态: {error}");
                None
            }
        }
    };
    let Some(_single_instance_guard) = acquire_single_instance() else {
        return;
    };
    #[cfg(windows)]
    drop(startup_gate);
    #[cfg(windows)]
    if let Some(target) = executable.as_deref().filter(|_| !helper_launch) {
        if oaoi_lib::update_restart::ensure_unprivileged_update().is_ok() {
            cleanup_resolved_update(target);
        }
    }

    #[cfg(windows)]
    {
        let update_pending = helper_launch
            || executable.as_deref().is_some_and(|target| {
                PendingUpdate::needs_confirmation(target).unwrap_or_else(|error| {
                    eprintln!("[update] 无法确认当前版本的更新状态: {error}");
                    true
                })
            });
        oaoi_lib::run_with_update_confirmation(Some(confirm_interrupted_update), update_pending);
    }
    #[cfg(not(windows))]
    oaoi_lib::run();
}

#[cfg(windows)]
const UPDATE_HANDOFF_MUTEX: &str = "Local\\OAOI_LAUNCHER_UPDATE_HANDOFF";

#[cfg(windows)]
struct UpdateHandoffGate(*mut std::ffi::c_void);

#[cfg(windows)]
impl UpdateHandoffGate {
    fn acquire(name: &str, wait_ms: u32) -> Result<Option<Self>, String> {
        let name = wide_null(name);
        let lock = unsafe { CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
        if lock.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        const WAIT_OBJECT_0: u32 = 0;
        const WAIT_ABANDONED: u32 = 0x80;
        const WAIT_TIMEOUT: u32 = 0x102;
        let result = unsafe { WaitForSingleObject(lock, wait_ms) };
        if matches!(result, WAIT_OBJECT_0 | WAIT_ABANDONED) {
            return Ok(Some(Self(lock)));
        }
        let error = std::io::Error::last_os_error();
        unsafe { CloseHandle(lock) };
        if result == WAIT_TIMEOUT {
            Ok(None)
        } else {
            Err(error.to_string())
        }
    }
}

#[cfg(windows)]
impl Drop for UpdateHandoffGate {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
struct SingleInstanceGuard {
    handle: Option<*mut std::ffi::c_void>,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

#[cfg(windows)]
fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    const ERROR_ALREADY_EXISTS: u32 = 183;

    let mutex_name = wide_null("Local\\OAOI_LAUNCHER_SINGLE_INSTANCE");
    let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 1, mutex_name.as_ptr()) };
    if handle.is_null() {
        return Some(SingleInstanceGuard { handle: None });
    }

    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        bring_existing_window_to_front();
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }

    Some(SingleInstanceGuard {
        handle: Some(handle),
    })
}

#[cfg(not(windows))]
struct SingleInstanceGuard;

#[cfg(not(windows))]
fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard)
}

#[cfg(windows)]
fn bring_existing_window_to_front() {
    let title = wide_null("oaoi - Minecraft启动器");
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return;
        }
        let _ = ShowWindow(hwnd, 9);
        let _ = SetForegroundWindow(hwnd);
    }
}

#[cfg(windows)]
fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
extern "system" {
    fn CreateMutexW(
        lpMutexAttributes: *mut std::ffi::c_void,
        bInitialOwner: i32,
        lpName: *const u16,
    ) -> *mut std::ffi::c_void;
    fn GetLastError() -> u32;
    fn CloseHandle(hObject: *mut std::ffi::c_void) -> i32;
    fn ReleaseMutex(hMutex: *mut std::ffi::c_void) -> i32;
    fn WaitForSingleObject(hHandle: *mut std::ffi::c_void, dwMilliseconds: u32) -> u32;
    fn FindWindowW(lpClassName: *const u16, lpWindowName: *const u16) -> *mut std::ffi::c_void;
    fn ShowWindow(hWnd: *mut std::ffi::c_void, nCmdShow: i32) -> i32;
    fn SetForegroundWindow(hWnd: *mut std::ffi::c_void) -> i32;
}

fn apply_update(args: &[String]) -> Result<(), String> {
    #[cfg(windows)]
    oaoi_lib::update_restart::ensure_unprivileged_update()?;

    let verification_index = args
        .len()
        .checked_sub(4)
        .ok_or("更新参数缺少摘要或版本号")?;
    let (args, verification) = args.split_at(verification_index);
    if verification[0] != "--sha256" || verification[2] != "--expected-version" {
        return Err("更新参数缺少摘要或版本号".to_string());
    }
    let expected_hash = oaoi_lib::normalize_update_sha256(&verification[1])?;
    let expected_version = oaoi_lib::parse_update_version(&verification[3])?;
    let current = oaoi_lib::parse_update_version(env!("CARGO_PKG_VERSION"))?;
    if !expected_version.cmp_precedence(&current).is_gt() {
        return Err("目标版本不高于当前版本，已停止替换".to_string());
    }
    let restart = UpdateRestart::from_args(args)?;
    #[cfg(windows)]
    let handoff =
        UpdateHandoffGate::acquire(UPDATE_HANDOFF_MUTEX, 250)?.ok_or("已有启动器更新正在交接")?;
    #[cfg(windows)]
    let prepared = if std::env::var_os("OAOI_UPDATE_EXPECT_HELPER_HANDOFF").is_some() {
        let target = args.get(2).ok_or("更新参数缺少目标程序路径")?;
        let new_exe = args.get(3).ok_or("更新参数缺少新版本路径")?;
        let marker = oaoi_lib::update_helper_handoff_marker(std::path::Path::new(new_exe))
            .ok_or("更新助手会话目录无效")?;
        let deadline = std::time::Instant::now() + oaoi_lib::UPDATE_HANDOFF_PREPARE_TIMEOUT;
        let target = std::path::Path::new(target);
        let new_exe = std::path::Path::new(new_exe);
        let mut transaction = prepare_running_update_handoff(target, deadline)?;
        remove_update_file_until(&new_exe.with_file_name("oaoi-update-ready"), Some(deadline))?;
        // 父窗口退出前，新程序和恢复副本须在目标卷写入并校验。
        let pending = prepare_update_payload(&transaction, target, new_exe, &expected_hash, &expected_version)?;
        if let Err(error) = publish_update_helper_result(&marker, "ready") {
            let _ = transaction.finish(target, &pending, false);
            return Err(error);
        }
        transaction.retry_deadline = None;
        std::env::remove_var("OAOI_UPDATE_EXPECT_HELPER_HANDOFF");
        Some((transaction, pending))
    } else {
        None
    };
    #[cfg(not(windows))]
    let prepared = None;
    let mut safe_to_restart = true;
    let result = apply_update_files(
        args,
        &restart,
        &expected_hash,
        &expected_version,
        prepared,
        &mut safe_to_restart,
    );
    #[cfg(windows)]
    drop(handoff);
    let error = match result {
        Ok(warning) => {
            if let Some(warning) = warning {
                show_update_cleanup_warning(&warning);
            }
            return Ok(());
        }
        Err(error) => error,
    };
    if safe_to_restart {
        if let Some(target) = args.get(2) {
            return match restart.restart_old(std::path::Path::new(target)) {
                Ok(()) => Err(error),
                Err(restart_error) => Err(format!("{}；恢复启动失败: {}", error, restart_error)),
            };
        }
    }
    #[cfg(windows)]
    if !safe_to_restart {
        if let Some(target) = args.get(2).map(std::path::Path::new) {
            if let Some(name) = target.file_name().and_then(|name| name.to_str()) {
                let recovery = target.with_file_name(format!("{name}{UPDATE_RECOVERY_SUFFIX}"));
                if matches!(update_file_exists(&recovery), Ok(true)) {
                    return Err(format!(
                        "{error}\n关闭启动器后可双击更新恢复程序：\n{}",
                        recovery.display()
                    ));
                }
            }
        }
    }
    Err(error)
}

struct UpdateRestart {
    #[cfg(windows)]
    client: Option<oaoi_lib::update_restart::RestartClient>,
}

impl UpdateRestart {
    fn from_args(args: &[String]) -> Result<Self, String> {
        #[cfg(windows)]
        {
            Ok(Self {
                client: oaoi_lib::update_restart::RestartClient::from_args(args)?,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = args;
            Ok(Self {})
        }
    }

    fn ensure_active(&self) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(client) = &self.client {
            return client.ensure_active();
        }
        Ok(())
    }

    fn wait_for_parent_exit(&self, pid: u32) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(client) = &self.client {
            return client.wait_for_parent_exit();
        }
        wait_for_process_exit(pid)
    }

    fn restart_old(&self, target: &std::path::Path) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(client) = &self.client {
            return client.restart_old();
        }
        std::process::Command::new(target)
            .env_remove("OAOI_UPDATE_HEALTH_MARKER")
            .env_remove("OAOI_UPDATE_EXPECTED_VERSION")
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

struct UpdateTransaction {
    staged: std::path::PathBuf,
    backup: std::path::PathBuf,
    journal: std::path::PathBuf,
    #[cfg(windows)]
    recovery: std::path::PathBuf,
    retry_deadline: Option<std::time::Instant>,
    _lock: std::fs::File,
}

impl UpdateTransaction {
    fn lock(target: &std::path::Path) -> Result<Self, String> {
        let journal = PendingUpdate::journal_path(target).ok_or("目标程序文件名无效")?;
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("目标程序文件名无效")?;
        let sidecar = |suffix| target.with_file_name(format!("{name}{suffix}"));
        let lock_path = sidecar(".oaoi_update_lock");
        update_file_exists(&lock_path)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0).custom_flags(0x00200000);
        }
        let lock = options
            .open(&lock_path)
            .map_err(|error| format!("无法锁定启动器更新事务: {}", error))?;
        Ok(Self {
            staged: sidecar(".oaoi_update_staged"),
            backup: sidecar(".oaoi_update_backup"),
            journal,
            #[cfg(windows)]
            recovery: sidecar(UPDATE_RECOVERY_SUFFIX),
            retry_deadline: None,
            _lock: lock,
        })
    }

    fn load(&self) -> Result<Option<PendingUpdate>, String> {
        PendingUpdate::load(&self.journal)
    }

    fn save(&self, state: &PendingUpdate) -> Result<(), String> {
        use std::io::Write;
        update_file_exists(&self.journal)?;
        let temporary = self
            .journal
            .with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        let result = (|| {
            let data = serde_json::to_vec(state).map_err(|error| error.to_string())?;
            file.write_all(&data)
                .and_then(|()| file.sync_all())
                .map_err(|error| error.to_string())?;
            drop(file);
            move_update_path_with_retry_until(&temporary, &self.journal, true, self.retry_deadline)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.map_err(|error| format!("保存更新事务失败: {}", error))
    }

    fn recover_previous(&self, target: &std::path::Path) -> Result<(), String> {
        if let Some(state) = self.load()? {
            return self.finish(target, &state, false);
        }
        if update_file_exists(&self.backup)? {
            if update_file_exists(target)? {
                // 旧更新器没有健康记录，保留无法证明已完成的备份。
                self.retain_backup("legacy")?;
            } else {
                restore_update_backup(target, &self.backup)?;
            }
        }
        Ok(())
    }

    fn has_verified_target(&self, target: &std::path::Path) -> Result<bool, String> {
        let Some(state) = self.load()? else {
            return Ok(false);
        };
        if !update_file_exists(target)? {
            return Ok(false);
        }
        let hash = oaoi_lib::file_sha256(target)?;
        Ok(hash == state.previous_sha256 || (state.confirmed && hash == state.replacement_sha256))
    }

    fn retain_backup(&self, suffix: &str) -> Result<(), String> {
        retain_update_file(&self.backup, suffix, self.retry_deadline)
    }

    #[cfg(windows)]
    fn retain_artifacts(&self, reason: &str) -> Result<(), String> {
        // 最后移走事务记录。归档中断时，下次正常启动还能继续处理剩余文件。
        for path in [&self.staged, &self.backup, &self.recovery, &self.journal] {
            if update_file_exists(path)? {
                retain_update_file(path, reason, self.retry_deadline)?;
            }
        }
        Ok(())
    }

    fn finish(
        &self,
        target: &std::path::Path,
        state: &PendingUpdate,
        replaced_in_this_session: bool,
    ) -> Result<(), String> {
        self.restore_or_confirm(target, state, replaced_in_this_session)?;
        if update_file_exists(&self.staged)? && oaoi_lib::file_sha256(&self.staged)? == state.replacement_sha256 {
            remove_update_file_until(&self.staged, self.retry_deadline)?;
        }
        #[cfg(windows)]
        if self.check_recovery_copy(&state.previous_sha256)? {
            remove_update_file(&self.recovery)?;
        }
        remove_update_file(&self.journal)
    }

    fn confirm_and_cleanup(
        &self,
        target: &std::path::Path,
        mut state: PendingUpdate,
    ) -> Result<Option<String>, String> {
        state.confirmed = true;
        self.save(&state).map_err(|error| {
            format!("新版本已启动，但健康确认未能保存，已保留旧版备份: {error}")
        })?;
        // 确认已落盘，备份暂时占用时保留更新记录供下次清理。
        Ok(self.finish(target, &state, false).err())
    }

    #[cfg(windows)]
    fn check_recovery_copy(&self, expected_hash: &str) -> Result<bool, String> {
        if !update_file_exists(&self.recovery)? {
            return Ok(false);
        }
        if oaoi_lib::file_sha256(&self.recovery)? == expected_hash {
            return Ok(true);
        }
        retain_update_file(&self.recovery, "damaged", self.retry_deadline)?;
        Ok(false)
    }

    fn restore_or_confirm(
        &self,
        target: &std::path::Path,
        state: &PendingUpdate,
        replaced_in_this_session: bool,
    ) -> Result<(), String> {
        let target_hash = update_file_exists(target)?
            .then(|| oaoi_lib::file_sha256(target))
            .transpose()?;
        let backup_hash = update_file_exists(&self.backup)?
            .then(|| oaoi_lib::file_sha256(&self.backup))
            .transpose()?;
        let old = Some(state.previous_sha256.as_str());
        let new = Some(state.replacement_sha256.as_str());
        let backup_damaged = backup_hash.is_some() && backup_hash.as_deref() != old;
        if (state.confirmed && target_hash.as_deref() == new) || target_hash.as_deref() == old {
            if backup_damaged {
                self.retain_backup("damaged")?;
            } else {
                remove_update_file(&self.backup)?;
            }
        } else if backup_damaged {
            return Err(format!(
                "备份与更新事务不匹配，已保留: {}",
                self.backup.display()
            ));
        } else if backup_hash.as_deref() == old
            && (target_hash.is_none() || target_hash.as_deref() == new || replaced_in_this_session)
        {
            // 上次替换尚未健康确认，先恢复已核对的原程序，再允许继续更新。
            restore_update_backup(target, &self.backup)?;
        } else {
            return Err(format!(
                "无法安全恢复上次更新，已保留事务与备份: {}",
                self.journal.display()
            ));
        }
        Ok(())
    }

    #[cfg(windows)]
    fn restore_from_recovery(
        &self,
        target: &std::path::Path,
        launcher: &std::path::Path,
    ) -> Result<(), String> {
        let state = self.load()?.ok_or("没有待恢复的启动器更新")?;
        if !update_file_exists(launcher)?
            || oaoi_lib::file_sha256(launcher)? != state.previous_sha256
        {
            return Err("恢复程序与更新记录的旧版摘要不一致".to_string());
        }
        let target_hash = update_file_exists(target)?
            .then(|| oaoi_lib::file_sha256(target))
            .transpose()?;
        let old = Some(state.previous_sha256.as_str());
        let new = Some(state.replacement_sha256.as_str());
        if target_hash.is_some() && target_hash.as_deref() != old && target_hash.as_deref() != new {
            return Err("目标程序与更新记录不一致，已保留更新事务和备份".to_string());
        }

        let backup_valid = if update_file_exists(&self.backup)? {
            if oaoi_lib::file_sha256(&self.backup)? == state.previous_sha256 {
                true
            } else {
                self.retain_backup("damaged")?;
                false
            }
        } else {
            false
        };
        let needs_restore =
            target_hash.is_none() || (target_hash.as_deref() == new && !state.confirmed);
        if needs_restore && !backup_valid {
            persist_verified_update_copy(launcher, &self.backup, &state.previous_sha256, self.retry_deadline)?;
        }
        // 当前恢复 EXE 仍在运行。原程序下次启动时再清理恢复文件与记录。
        self.restore_or_confirm(target, &state, false)
    }
}

fn retain_update_file(
    path: &std::path::Path,
    suffix: &str,
    retry_deadline: Option<std::time::Instant>,
) -> Result<(), String> {
    let name = path.file_name().ok_or("更新文件缺少文件名")?;
    let retained = path.with_file_name(format!(
        "{}.{:016x}.{suffix}",
        name.to_string_lossy(),
        rand::random::<u64>()
    ));
    move_update_path_with_retry_until(path, &retained, false, retry_deadline)
        .map_err(|error| format!("归档更新文件失败 {}：{error}", path.display()))
}

#[cfg(windows)]
fn recovery_target(executable: &std::path::Path) -> Option<std::path::PathBuf> {
    let name = executable
        .file_name()?
        .to_str()?
        .strip_suffix(UPDATE_RECOVERY_SUFFIX)?;
    let target = executable.with_file_name(name);
    target
        .extension()?
        .eq_ignore_ascii_case("exe")
        .then_some(target)
}

#[cfg(windows)]
fn recover_update_from_launcher(
    recovery: &std::path::Path,
    target: &std::path::Path,
) -> Result<(), String> {
    oaoi_lib::update_restart::ensure_unprivileged_update()?;
    let handoff = UpdateHandoffGate::acquire(UPDATE_HANDOFF_MUTEX, 0)?
        .ok_or("更新助手仍在运行，请等交接结束后再恢复")?;
    let single_instance =
        acquire_single_instance().ok_or("请先关闭当前启动器，再运行更新恢复程序")?;
    let transaction = UpdateTransaction::lock(target)?;
    transaction.restore_from_recovery(target, recovery)?;
    drop(transaction);
    drop(single_instance);
    drop(handoff);
    std::process::Command::new(target)
        .env_remove("OAOI_UPDATE_HEALTH_MARKER")
        .env_remove("OAOI_UPDATE_EXPECTED_VERSION")
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("启动恢复后的程序失败: {error}"))
}

#[cfg(windows)]
fn cleanup_resolved_update(target: &std::path::Path) {
    if let Ok(Some(error)) | Err(error) = finish_startup_update(target, false) {
        eprintln!("[update] 清理已解决的更新事务失败: {error}");
    }
}

#[cfg(windows)]
fn confirm_interrupted_update() -> Result<Option<String>, String> {
    let target = std::env::current_exe()
        .map_err(|error| format!("无法确定正在运行的启动器路径: {error}"))?;
    let warning = match oaoi_lib::update_restart::ensure_unprivileged_update() {
        Ok(()) => finish_startup_update(&target, true)?,
        Err(error) if PendingUpdate::needs_confirmation(&target)? => return Err(error),
        Err(_) => None,
    };
    if PendingUpdate::needs_confirmation(&target)? {
        return Err("上次更新尚未提交，请稍后重新启动启动器。".to_string());
    }
    Ok(warning)
}

#[cfg(windows)]
fn finish_startup_update(
    target: &std::path::Path,
    frontend_ready: bool,
) -> Result<Option<String>, String> {
    let Some(journal) = PendingUpdate::journal_path(target) else {
        return Ok(None);
    };
    if !update_file_exists(&journal)? {
        return Ok(None);
    }
    // 更新助手持锁时由它确认，锁释放后新版可补交确认。
    let transaction = match UpdateTransaction::lock(target) {
        Ok(transaction) => transaction,
        Err(error) => return Ok(Some(error)),
    };
    match PendingUpdate::load_checked(&transaction.journal) {
        Ok(state) => finish_loaded_update(&transaction, target, frontend_ready, state),
        Err(PendingUpdateReadError::Damaged(error))
            if frontend_ready && std::env::var_os("OAOI_UPDATE_HEALTH_MARKER").is_none() =>
        {
            // 只有正常启动且前端就绪时才归档无法判定的事务。试运行仍由更新助手处理。
            oaoi_lib::ensure_update_login_configured()?;
            transaction.retain_artifacts("damaged")?;
            Ok(Some(format!("上次更新记录无法解析，已保留事务文件和备份: {error}")))
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn report_update_handoff_failure(args: &[String], error: &str) -> Result<(), String> {
    let marker = args.get(3)
        .and_then(|new_exe| oaoi_lib::update_helper_handoff_marker(std::path::Path::new(new_exe)))
        .ok_or("更新助手会话目录无效，无法报告预检结果")?;
    let detail: String = error.chars().take(1000).collect();
    publish_update_helper_result(&marker, &format!("error\n{detail}"))
}

#[cfg(windows)]
fn publish_update_helper_result(marker: &std::path::Path, report: &str) -> Result<(), String> {
    use std::io::Write;

    let temporary = marker.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("无法写入更新交接结果: {error}"))?;
    let result = file.write_all(report.as_bytes());
    drop(file);
    let result = result.and_then(|()| windows_paths::move_path_to_vacant_name(&temporary, marker));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|error| format!("无法通知启动器更新交接结果: {error}"))
}

#[cfg(windows)]
fn prepare_running_update_handoff(
    target: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<UpdateTransaction, String> {
    if !update_file_exists(target)? {
        return Err("交接前找不到正在运行的启动器文件".to_string());
    }
    let mut transaction = UpdateTransaction::lock(target)?;
    transaction.retry_deadline = Some(deadline);
    if update_file_exists(&transaction.journal)? {
        if let Some(error) = finish_running_update(&transaction, target, true)? {
            return Err(error);
        }
    } else if update_file_exists(&transaction.backup)? {
        // 旧更新器没有日志，归档备份供核验，不覆盖仍在运行的程序。
        transaction.retain_backup("legacy")?;
    }
    // 暂存文件被占用时让当前启动器保持运行，等待复用同一份交接预算。
    remove_update_file_until(&transaction.staged, Some(deadline))?;
    Ok(transaction)
}

#[cfg(windows)]
fn finish_running_update(
    transaction: &UpdateTransaction,
    target: &std::path::Path,
    frontend_ready: bool,
) -> Result<Option<String>, String> {
    finish_loaded_update(transaction, target, frontend_ready, transaction.load()?)
}

#[cfg(windows)]
fn finish_loaded_update(
    transaction: &UpdateTransaction,
    target: &std::path::Path,
    frontend_ready: bool,
    state: Option<PendingUpdate>,
) -> Result<Option<String>, String> {
    let Some(mut state) = state else {
        return Ok(None);
    };
    let current_hash = oaoi_lib::file_sha256(target)?;
    if current_hash == state.previous_sha256 {
        return Ok(transaction.finish(target, &state, false).err());
    }
    if current_hash == state.replacement_sha256 {
        if !state.confirmed && frontend_ready {
            oaoi_lib::ensure_update_login_configured()?;
            state.confirmed = true;
            transaction.save(&state)?;
        }
        if state.confirmed {
            return Ok(transaction.finish(target, &state, false).err());
        }
    } else if frontend_ready {
        // 同路径的第三个版本已经运行至前端就绪，保留旧事务文件供人工恢复。
        return Ok(transaction.retain_artifacts("superseded").err());
    }
    Ok(None)
}

#[cfg(windows)]
fn persist_verified_update_copy(
    source: &std::path::Path,
    destination: &std::path::Path,
    expected_hash: &str,
    deadline: Option<std::time::Instant>,
) -> Result<(), String> {
    if update_file_exists(destination)? {
        return if oaoi_lib::file_sha256(destination)? == expected_hash {
            Ok(())
        } else {
            Err(format!(
                "更新恢复路径已被其他文件占用: {}",
                destination.display()
            ))
        };
    }

    let temporary = destination.with_extension(format!("{:032x}.tmp", rand::random::<u128>()));
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)
        .map_err(|error| format!("创建临时恢复文件失败: {error}"))?;
    let result = (|| {
        copy_with_retry(source, &temporary, deadline)?;
        if oaoi_lib::file_sha256(&temporary)? != expected_hash {
            return Err("更新恢复副本校验失败".to_string());
        }
        move_update_path_with_retry_until(&temporary, destination, false, deadline)
    })();
    if result.is_err() {
        let _ = remove_update_file(&temporary);
    }
    result
}

fn remove_update_file(path: &std::path::Path) -> Result<(), String> {
    remove_update_file_until(path, None)
}

fn remove_update_file_until(
    path: &std::path::Path,
    deadline: Option<std::time::Instant>,
) -> Result<(), String> {
    while update_file_exists(path)? {
        let error = match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => error,
        };
        let remaining = deadline
            .map(|end| end.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default();
        if !matches!(error.raw_os_error(), Some(32 | 33)) || remaining.is_zero() {
            return Err(format!("清理更新文件失败 {}: {error}", path.display()));
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(200)));
    }
    Ok(())
}

fn rollback_update(
    transaction: &UpdateTransaction,
    target: &std::path::Path,
    pending: &PendingUpdate,
    error: String,
    safe_to_restart: &mut bool,
) -> Result<Option<String>, String> {
    match transaction.finish(target, pending, true) {
        Ok(()) => {
            *safe_to_restart = true;
            Err(format!("{}，已恢复旧版本", error))
        }
        Err(recovery_error) => {
            let restored = matches!(update_file_exists(target), Ok(true))
                && oaoi_lib::file_sha256(target).is_ok_and(|hash| hash == pending.previous_sha256);
            if restored {
                *safe_to_restart = true;
                Err(format!(
                    "{error}，已恢复旧版本，仍有更新文件待清理: {recovery_error}"
                ))
            } else {
                Err(format!("{error}，恢复旧版本失败: {recovery_error}"))
            }
        }
    }
}

fn prepare_update_payload(
    transaction: &UpdateTransaction,
    target: &std::path::Path,
    new_exe: &std::path::Path,
    expected_hash: &str,
    expected_version: &semver::Version,
) -> Result<PendingUpdate, String> {
    if !update_file_exists(new_exe)? {
        return Err(format!("找不到已下载的新版本: {}", new_exe.display()));
    }
    remove_update_file_until(&transaction.staged, transaction.retry_deadline)?;
    let result = (|| {
        copy_with_retry(new_exe, &transaction.staged, transaction.retry_deadline)
            .map_err(|error| format!("准备新版本文件失败: {error}"))?;
        oaoi_lib::verify_update_file(&transaction.staged, expected_hash, expected_version)?;
        let pending = PendingUpdate {
            previous_sha256: oaoi_lib::file_sha256(target)?,
            replacement_sha256: expected_hash.to_owned(),
            confirmed: false,
        };
        transaction.save(&pending)?;
        #[cfg(windows)]
        {
            let recovery = (|| {
                if !transaction.check_recovery_copy(&pending.previous_sha256)? {
                    persist_verified_update_copy(
                        target, &transaction.recovery, &pending.previous_sha256, transaction.retry_deadline,
                    )?;
                }
                Ok::<_, String>(())
            })();
            if let Err(error) = recovery {
                let _ = transaction.finish(target, &pending, false);
                return Err(format!("准备更新恢复程序失败: {error}"));
            }
        }
        if transaction.retry_deadline.is_some_and(|end| std::time::Instant::now() >= end) {
            let _ = transaction.finish(target, &pending, false);
            return Err("准备更新文件超时".to_string());
        }
        Ok(pending)
    })();
    if result.is_err() {
        let _ = remove_update_file(&transaction.staged);
    }
    result
}

fn apply_update_files(
    args: &[String],
    restart: &UpdateRestart,
    expected_hash: &str,
    expected_version: &semver::Version,
    prepared: Option<(UpdateTransaction, PendingUpdate)>,
    safe_to_restart: &mut bool,
) -> Result<Option<String>, String> {
    let target = args
        .get(2)
        .map(std::path::PathBuf::from)
        .ok_or("更新参数缺少目标程序路径")?;
    let new_exe = args
        .get(3)
        .map(std::path::PathBuf::from)
        .ok_or("更新参数缺少新版本路径")?;
    let pid = args.get(4).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);

    restart.wait_for_parent_exit(pid)?;
    restart.ensure_active()?;
    *safe_to_restart = false;
    let health_marker = new_exe.with_file_name("oaoi-update-ready");
    let (transaction, pending) = match prepared {
        Some((transaction, pending)) => {
            if oaoi_lib::file_sha256(&target)? != pending.previous_sha256 {
                return Err("交接期间当前启动器文件已变化，已保留更新事务和恢复副本".into());
            }
            *safe_to_restart = true;
            (transaction, pending)
        }
        None => {
            let transaction = UpdateTransaction::lock(&target)?;
            if let Err(error) = transaction.recover_previous(&target) {
                *safe_to_restart = transaction.has_verified_target(&target).unwrap_or(false);
                return Err(error);
            }
            *safe_to_restart = true;
            remove_update_file(&health_marker)?;
            let pending = prepare_update_payload(&transaction, &target, &new_exe, expected_hash, expected_version)?;
            (transaction, pending)
        }
    };
    // 旧版退出期间暂存文件可能被外部程序修改，替换前仍核对实际将要使用的文件。
    let verify = oaoi_lib::verify_update_file(&transaction.staged, expected_hash, expected_version);
    if let Err(error) = verify {
        return rollback_update(&transaction, &target, &pending, error, safe_to_restart);
    }
    restart.ensure_active()?;
    *safe_to_restart = false;
    if let Err(error) = replace_with_backup(&target, &transaction.staged, &transaction.backup) {
        let _ = remove_update_file(&transaction.staged);
        return rollback_update(
            &transaction,
            &target,
            &pending,
            format!("替换新版本失败: {}", error),
            safe_to_restart,
        );
    }

    if let Err(error) = oaoi_lib::verify_update_file(&target, expected_hash, expected_version) {
        return rollback_update(&transaction, &target, &pending, error, safe_to_restart);
    }
    if let Err((error, stopped)) =
        start_updated_launcher(restart, &target, &health_marker, expected_version)
    {
        if !stopped {
            return Err(format!(
                "{}；未能确认新版本已停止，旧版备份保留在 {}",
                error,
                transaction.backup.display()
            ));
        }
        return rollback_update(
            &transaction,
            &target,
            &pending,
            format!("新版本未能正常启动: {}", error),
            safe_to_restart,
        );
    }

    let cleanup_warning = transaction.confirm_and_cleanup(&target, pending)?;
    let _ = remove_update_file(&health_marker);
    let _ = remove_update_file(&new_exe);
    Ok(cleanup_warning)
}

fn start_updated_launcher(
    restart: &UpdateRestart,
    target: &std::path::Path,
    health_marker: &std::path::Path,
    expected_version: &semver::Version,
) -> Result<(), (String, bool)> {
    #[cfg(windows)]
    if let Some(client) = &restart.client {
        client
            .start_new()
            .map_err(|failure| (failure.message, failure.safe_to_restore))?;
        if let Err(error) = client.finish() {
            return match client.stop_new() {
                Ok(()) => Err((error, true)),
                Err(stop_error) => Err((format!("{}；{}", error, stop_error), false)),
            };
        }
        return Ok(());
    }
    #[cfg(not(windows))]
    let _ = restart;

    let mut child = std::process::Command::new(target)
        .env("OAOI_UPDATE_HEALTH_MARKER", health_marker)
        .env("OAOI_UPDATE_EXPECTED_VERSION", expected_version.to_string())
        .spawn()
        .map_err(|error| (format!("启动新版本失败: {}", error), true))?;
    if let Err(error) = wait_for_update_health(&mut child, health_marker) {
        return match terminate_update_child(&mut child) {
            Ok(()) => Err((error, true)),
            Err(stop_error) => Err((format!("{}；{}", error, stop_error), false)),
        };
    }
    Ok(())
}

fn wait_for_update_health(
    child: &mut std::process::Child,
    marker: &std::path::Path,
) -> Result<(), String> {
    let started = std::time::Instant::now();
    let mut saw_ready = false;
    loop {
        let ready = match oaoi_lib::read_update_marker_result(marker) {
            Some(Ok(())) => true,
            Some(Err(error)) => return Err(error),
            None => false,
        };
        match child
            .try_wait()
            .map_err(|error| format!("检查新版本进程失败: {}", error))?
        {
            Some(status) => {
                return Err(format!("进程提前退出: {}", status));
            }
            None if ready && saw_ready => return Ok(()),
            None => saw_ready = ready,
        }
        // 连续两次就绪才提交，拦截写入标记后立即退出的进程。
        if started.elapsed() >= std::time::Duration::from_secs(120) {
            return Err("等待新版本健康确认超时".to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn terminate_update_child(child: &mut std::process::Child) -> Result<(), String> {
    if child
        .try_wait()
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Ok(());
    }
    let kill = child.kill();
    let started = std::time::Instant::now();
    loop {
        if child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Ok(());
        }
        if let Err(error) = &kill {
            return Err(format!("停止新版本失败: {}", error));
        }
        if started.elapsed() >= std::time::Duration::from_secs(5) {
            return Err("等待新版本停止超时".to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn restore_update_backup(target: &std::path::Path, backup: &std::path::Path) -> Result<(), String> {
    if !backup.is_file() {
        return Err(format!("找不到旧版本备份: {}", backup.display()));
    }
    rename_with_retry(backup, target)
}

fn copy_with_retry(
    source: &std::path::Path,
    target: &std::path::Path,
    deadline: Option<std::time::Instant>,
) -> Result<(), String> {
    use std::time::{Duration, Instant};
    let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(30));
    if Instant::now() >= deadline {
        return Err("准备更新文件超时".to_string());
    }
    loop {
        let error = match std::fs::copy(source, target) {
            Ok(_) => {
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(target)
                    .map_err(|error| error.to_string())?;
                return file.sync_all().map_err(|error| error.to_string());
            }
            Err(error) => error,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(error.to_string());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(500)));
    }
}

fn rename_with_retry(source: &std::path::Path, target: &std::path::Path) -> Result<(), String> {
    move_update_path_with_retry(source, target, true)
}

fn move_update_path_with_retry(
    source: &std::path::Path,
    target: &std::path::Path,
    replace: bool,
) -> Result<(), String> {
    move_update_path_with_retry_until(source, target, replace, None)
}

fn move_update_path_with_retry_until(
    source: &std::path::Path,
    target: &std::path::Path,
    replace: bool,
    retry_deadline: Option<std::time::Instant>,
) -> Result<(), String> {
    #[cfg(windows)]
    let rename = || {
        if !replace {
            return windows_paths::move_path_to_vacant_name(source, target);
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(source: *const u16, target: *const u16, flags: u32) -> i32;
        }
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let source = windows_paths::extended_path_wide(source)?;
        let target = windows_paths::extended_path_wide(target)?;
        // 更新记录替换必须落盘，进程退出后仍能读取已确认状态。
        let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
        let moved = unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), flags) };
        if moved != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    #[cfg(not(windows))]
    let rename = || {
        if replace {
            std::fs::rename(source, target)
        } else {
            std::fs::hard_link(source, target)?;
            std::fs::remove_file(source)
        }
    };
    let deadline = retry_deadline
        .unwrap_or_else(|| std::time::Instant::now() + std::time::Duration::from_secs(30));
    loop {
        let error = match rename() {
            Ok(()) => return Ok(()),
            Err(error) if !replace && error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(format!(
                    "更新恢复路径已被其他文件占用: {}",
                    target.display()
                ));
            }
            Err(error) => error,
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(error.to_string());
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(500)));
    }
}

#[cfg(windows)]
fn replace_with_backup(
    target: &std::path::Path,
    replacement: &std::path::Path,
    backup: &std::path::Path,
) -> Result<(), String> {
    extern "system" {
        fn ReplaceFileW(
            replaced_file_name: *const u16,
            replacement_file_name: *const u16,
            backup_file_name: *const u16,
            replace_flags: u32,
            exclude: *mut std::ffi::c_void,
            reserved: *mut std::ffi::c_void,
        ) -> i32;
    }

    // 备份后缀可能让路径超过 MAX_PATH，三个路径统一使用扩展前缀。
    let target = windows_paths::extended_path_wide(target).map_err(|error| error.to_string())?;
    let replacement =
        windows_paths::extended_path_wide(replacement).map_err(|error| error.to_string())?;
    let backup = windows_paths::extended_path_wide(backup).map_err(|error| error.to_string())?;
    let result = unsafe {
        ReplaceFileW(
            target.as_ptr(),
            replacement.as_ptr(),
            backup.as_ptr(),
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error().to_string())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_with_backup(
    target: &std::path::Path,
    replacement: &std::path::Path,
    backup: &std::path::Path,
) -> Result<(), String> {
    std::fs::rename(target, backup).map_err(|e| e.to_string())?;
    if let Err(error) = std::fs::rename(replacement, target) {
        let _ = std::fs::rename(backup, target);
        return Err(error.to_string());
    }
    Ok(())
}

#[cfg(windows)]
fn show_update_error(message: &str) {
    show_update_message("oaoi 更新失败", message, 0x10);
}

#[cfg(windows)]
fn show_update_cleanup_warning(message: &str) {
    show_update_message(
        "oaoi 已更新",
        &format!("新版本已启动。保留的更新文件将在下次启动时继续清理。\n\n{message}"),
        0x30,
    );
}

#[cfg(windows)]
fn show_update_message(title: &str, message: &str, icon: u32) {
    extern "system" {
        fn MessageBoxW(
            window: *mut std::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            kind: u32,
        ) -> i32;
    }

    let text = wide_null(message);
    let caption = wide_null(title);
    unsafe {
        let _ = MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            icon | 0x40000,
        );
    }
}

#[cfg(not(windows))]
fn show_update_error(message: &str) {
    eprintln!("更新失败: {}", message);
}

#[cfg(not(windows))]
fn show_update_cleanup_warning(message: &str) {
    eprintln!("更新已完成，清理待重试: {message}");
}

#[cfg(windows)]
fn wait_for_process_exit(pid: u32) -> Result<(), String> {
    if pid == 0 {
        return Ok(());
    }

    const SYNCHRONIZE: u32 = 0x00100000;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 0x102;

    extern "system" {
        fn OpenProcess(
            dwDesiredAccess: u32,
            bInheritHandle: i32,
            dwProcessId: u32,
        ) -> *mut std::ffi::c_void;
    }

    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            // 只有 PID 已不存在才能按退出处理，拒绝访问并不代表进程已经结束。
            return if error.raw_os_error() == Some(87) {
                Ok(())
            } else {
                Err(format!("无法确认旧启动器是否退出: {}", error))
            };
        }
        let wait_result = WaitForSingleObject(handle, 120_000);
        let _ = CloseHandle(handle);
        match wait_result {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err("等待旧启动器退出超时".to_string()),
            other => Err(format!("等待旧启动器退出失败: {}", other)),
        }
    }
}

#[cfg(not(windows))]
fn wait_for_process_exit(_pid: u32) -> Result<(), String> {
    std::thread::sleep(std::time::Duration::from_secs(1));
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_paths::test_support::LongPathDirectory;

    #[test]
    fn 更新接管期间其他启动线程不能取得交接锁() {
        let name = format!(
            "Local\\OAOI_TEST_UPDATE_HANDOFF_{}_{:032x}",
            std::process::id(),
            rand::random::<u128>()
        );
        let helper = UpdateHandoffGate::acquire(&name, 0).unwrap().unwrap();
        let other_name = name.clone();
        std::thread::spawn(move || {
            assert!(UpdateHandoffGate::acquire(&other_name, 0)
                .unwrap()
                .is_none());
        })
        .join()
        .unwrap();
        drop(helper);
        assert!(UpdateHandoffGate::acquire(&name, 0).unwrap().is_some());
    }

    #[test]
    fn 新版已确认时备份占用保留清理记录() {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = LongPathDirectory::with_minimum_length("update-cleanup", 0);
        let target = fixture.path.join("oaoi.exe");
        let transaction = UpdateTransaction::lock(&target).unwrap();
        std::fs::write(&target, b"new launcher").unwrap();
        std::fs::write(&transaction.backup, b"old launcher").unwrap();
        let pending = PendingUpdate {
            previous_sha256: oaoi_lib::file_sha256(&transaction.backup).unwrap(),
            replacement_sha256: oaoi_lib::file_sha256(&target).unwrap(),
            confirmed: false,
        };
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&transaction.backup)
            .unwrap();
        let warning = transaction
            .confirm_and_cleanup(&target, pending)
            .unwrap()
            .unwrap();
        assert!(warning.contains("清理更新文件失败"));
        assert!(transaction.load().unwrap().unwrap().confirmed);
        assert!(transaction.backup.is_file());
        assert!(transaction.has_verified_target(&target).unwrap());
        assert!(finish_running_update(&transaction, &target, true)
            .unwrap()
            .is_some());
        assert!(!PendingUpdate::needs_confirmation(&target).unwrap());
        assert!(transaction.recover_previous(&target).is_err());
        drop(locked);
        transaction.recover_previous(&target).unwrap();
        assert!(!transaction.backup.exists());
        assert!(transaction.load().unwrap().is_none());
        assert_eq!(std::fs::read(target).unwrap(), b"new launcher");
    }

    #[test]
    fn 回滚旧版后恢复副本占用仍允许重启() {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = LongPathDirectory::with_minimum_length("update-rollback-cleanup", 0);
        let target = fixture.path.join("oaoi.exe");
        let transaction = UpdateTransaction::lock(&target).unwrap();
        std::fs::write(&target, b"new launcher").unwrap();
        std::fs::write(&transaction.backup, b"old launcher").unwrap();
        std::fs::write(&transaction.recovery, b"old launcher").unwrap();
        let pending = PendingUpdate {
            previous_sha256: oaoi_lib::file_sha256(&transaction.backup).unwrap(),
            replacement_sha256: oaoi_lib::file_sha256(&target).unwrap(),
            confirmed: false,
        };
        transaction.save(&pending).unwrap();
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&transaction.recovery)
            .unwrap();

        let mut restart = false;
        let error = rollback_update(
            &transaction,
            &target,
            &pending,
            "新版未启动".into(),
            &mut restart,
        )
        .unwrap_err();
        assert!(restart, "{error}");
        assert!(error.contains("仍有更新文件待清理"), "{error}");
        assert_eq!(std::fs::read(&target).unwrap(), b"old launcher");
        assert!(transaction.load().unwrap().is_some());
        drop(locked);
        transaction.recover_previous(&target).unwrap();
        assert!(!transaction.recovery.exists());
        assert!(transaction.load().unwrap().is_none());
    }

    #[test]
    fn 退出前已验证新版与恢复副本且坏包不触发交接() {
        use crate::windows_paths::test_support::LongPathDirectory;
        let fixture = LongPathDirectory::with_minimum_length("update-payload-preflight", 0);
        let target = fixture.path.join("oaoi.exe");
        let downloaded = fixture.path.join("downloaded.exe");
        std::fs::write(&target, b"current-launcher").unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), &downloaded).unwrap();
        let transaction = prepare_running_update_handoff(
            &target, std::time::Instant::now() + std::time::Duration::from_secs(30),
        ).unwrap();
        let version = oaoi_lib::parse_update_version(env!("CARGO_PKG_VERSION")).unwrap();
        assert!(prepare_update_payload(&transaction, &target, &downloaded, &"0".repeat(64), &version).is_err());
        assert!(!transaction.staged.exists());
        assert!(transaction.load().unwrap().is_none());

        let hash = oaoi_lib::file_sha256(&downloaded).unwrap();
        let pending = prepare_update_payload(&transaction, &target, &downloaded, &hash, &version).unwrap();
        assert_eq!(oaoi_lib::file_sha256(&transaction.staged).unwrap(), hash);
        assert_eq!(std::fs::read(&target).unwrap(), b"current-launcher");
        assert_eq!(std::fs::read(&transaction.recovery).unwrap(), b"current-launcher");
        assert!(!transaction.load().unwrap().unwrap().confirmed);
        transaction.finish(&target, &pending, false).unwrap();
        assert!(!transaction.staged.exists());
        assert!(!transaction.recovery.exists());
    }

    #[test]
    fn 旧暂存文件被占用时交接预检失败且允许重试() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = LongPathDirectory::with_minimum_length("update-staged-preflight", 0);
        let target = fixture.path.join("oaoi.exe");
        let staged = target.with_file_name("oaoi.exe.oaoi_update_staged");
        std::fs::write(&target, b"current").unwrap();
        std::fs::write(&staged, b"stale").unwrap();
        let lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(&staged).unwrap();
        assert!(prepare_running_update_handoff(&target, std::time::Instant::now()).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"current");
        drop(lock);
        let transaction = prepare_running_update_handoff(&target, std::time::Instant::now()).unwrap();
        assert!(!transaction.staged.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"current");
    }

    #[test]
    fn 交接前的错误通过有效会话有界传回() {
        let root = std::env::temp_dir().join("oaoi_update");
        std::fs::create_dir_all(&root).unwrap();
        let session = root.join(format!("session-{}-{}", std::process::id(), rand::random::<u64>()));
        std::fs::create_dir(&session).unwrap();
        let new_exe = session.join("oaoi.exe");
        let args = vec![String::new(), "--apply-update".into(), String::new(), new_exe.to_string_lossy().into_owned()];
        let early_error = "已有启动器更新正在交接".repeat(150);
        report_update_handoff_failure(&args, &early_error).unwrap();
        let marker = oaoi_lib::update_helper_handoff_marker(&new_exe).unwrap();
        let report = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(report.strip_prefix("error\n").unwrap().chars().count(), 1000);
        assert!(report.len() <= 4096 && report.contains("已有启动器更新正在交接"));
        std::fs::remove_file(marker).unwrap();
        std::fs::remove_dir(session).unwrap();
    }

    #[test]
    fn 无日志的旧备份占用时在交接前保留当前程序() {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = LongPathDirectory::with_minimum_length("update-preflight-legacy", 0);
        let target = fixture.path.join("oaoi.exe");
        let backup = target.with_file_name("oaoi.exe.oaoi_update_backup");
        std::fs::write(&target, b"current launcher").unwrap();
        std::fs::write(&backup, b"legacy backup").unwrap();
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&backup)
            .unwrap();
        assert!(prepare_running_update_handoff(&target, std::time::Instant::now()).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"current launcher");
        assert_eq!(std::fs::read(&backup).unwrap(), b"legacy backup");
        drop(locked);

        let prepared = prepare_running_update_handoff(&target, std::time::Instant::now()).unwrap();
        assert!(UpdateTransaction::lock(&target).is_err());
        drop(prepared);
        assert!(UpdateTransaction::lock(&target).is_ok());
        assert!(!backup.exists());
        let retained: Vec<_> = std::fs::read_dir(&fixture.path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|suffix| suffix == "legacy"))
            .collect();
        assert_eq!(retained.len(), 1);
        assert_eq!(std::fs::read(&retained[0]).unwrap(), b"legacy backup");
        assert_eq!(std::fs::read(target).unwrap(), b"current launcher");
    }

    #[test]
    fn 暂存文件校验失败时保留原启动器() {
        let fixture = LongPathDirectory::with_minimum_length("update-check", 0);
        let target = fixture.path.join("oaoi.exe");
        let downloaded = fixture.path.join("oaoi.new.exe");
        std::fs::write(&target, b"old-launcher").unwrap();
        std::fs::write(&downloaded, b"invalid-download").unwrap();
        let args = vec![
            "test".to_string(),
            "--apply-update".to_string(),
            target.to_string_lossy().into_owned(),
            downloaded.to_string_lossy().into_owned(),
            "0".to_string(),
        ];
        let restart = UpdateRestart::from_args(&args).unwrap();
        let mut safe_to_restart = true;
        let expected_version = oaoi_lib::parse_update_version("999.0.0").unwrap();
        let error = apply_update_files(
            &args,
            &restart,
            &"0".repeat(64),
            &expected_version,
            None,
            &mut safe_to_restart,
        )
        .unwrap_err();
        assert!(error.contains("SHA-256"));
        assert!(safe_to_restart);
        assert_eq!(std::fs::read(&target).unwrap(), b"old-launcher");
        assert!(!fixture.path.join("oaoi.exe.oaoi_update_staged").exists());
    }

    #[test]
    fn 摘要一致但缺少可执行版本时保留原启动器() {
        use sha2::{Digest, Sha256};

        let fixture = LongPathDirectory::with_minimum_length("update-version", 0);
        let target = fixture.path.join("oaoi.exe");
        let downloaded = fixture.path.join("oaoi.new.exe");
        let bytes = b"not-an-executable";
        std::fs::write(&target, b"old-launcher").unwrap();
        std::fs::write(&downloaded, bytes).unwrap();
        let args = vec![
            "test".to_string(),
            "--apply-update".to_string(),
            target.to_string_lossy().into_owned(),
            downloaded.to_string_lossy().into_owned(),
            "0".to_string(),
        ];
        let restart = UpdateRestart::from_args(&args).unwrap();
        let mut safe_to_restart = true;
        let expected_version = oaoi_lib::parse_update_version("999.0.0").unwrap();
        let error = apply_update_files(
            &args,
            &restart,
            &format!("{:x}", Sha256::digest(bytes)),
            &expected_version,
            None,
            &mut safe_to_restart,
        )
        .unwrap_err();
        assert!(error.contains("Windows 版本资源"));
        assert!(safe_to_restart);
        assert_eq!(std::fs::read(&target).unwrap(), b"old-launcher");
        assert!(!fixture.path.join("oaoi.exe.oaoi_update_staged").exists());
    }

    #[test]
    fn 中文长路径暂存程序会校验实际发行版本() {
        use sha2::{Digest, Sha256};

        let fixture = LongPathDirectory::new("update-version-long");
        let staged = fixture.path.join("oaoi.exe.oaoi_update_staged");
        let executable = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let hash = format!("{:x}", Sha256::digest(&executable));
        std::fs::write(&staged, executable).unwrap();
        let current = oaoi_lib::parse_update_version(env!("CARGO_PKG_VERSION")).unwrap();
        oaoi_lib::verify_update_file(&staged, &hash, &current).unwrap();
        let mut other = current.clone();
        other.patch += 1;
        let error = oaoi_lib::verify_update_file(&staged, &hash, &other).unwrap_err();
        assert!(error.contains("不一致"));
    }

    #[test]
    fn 中断更新只在已持久确认时清理旧版备份() {
        for confirmed in [false, true] {
            let fixture = LongPathDirectory::new("update-pending");
            let target = fixture.path.join("oaoi.exe");
            let files = UpdateTransaction::lock(&target).unwrap();
            std::fs::write(&target, b"old").unwrap();
            std::fs::write(&files.staged, b"new").unwrap();
            let state = PendingUpdate {
                previous_sha256: oaoi_lib::file_sha256(&target).unwrap(),
                replacement_sha256: oaoi_lib::file_sha256(&files.staged).unwrap(),
                confirmed: false,
            };
            files.save(&state).unwrap();
            replace_with_backup(&target, &files.staged, &files.backup).unwrap();
            if confirmed {
                files
                    .save(&PendingUpdate {
                        confirmed: true,
                        ..state
                    })
                    .unwrap();
            }
            drop(files);

            let files = UpdateTransaction::lock(&target).unwrap();
            files.recover_previous(&target).unwrap();
            assert_eq!(
                std::fs::read(&target).unwrap(),
                if confirmed { b"new" } else { b"old" }
            );
            assert!(!files.backup.exists());
            assert!(!files.journal.exists());
        }
    }

    #[test]
    fn 独立恢复程序可在原备份丢失时恢复已校验的旧版() {
        let fixture = LongPathDirectory::new("update-independent-recovery");
        let target = fixture.path.join("启动器.exe");
        let transaction = UpdateTransaction::lock(&target).unwrap();
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&transaction.staged, b"new").unwrap();
        let pending = PendingUpdate {
            previous_sha256: oaoi_lib::file_sha256(&target).unwrap(),
            replacement_sha256: oaoi_lib::file_sha256(&transaction.staged).unwrap(),
            confirmed: false,
        };
        transaction.save(&pending).unwrap();
        std::fs::write(&transaction.recovery, b"unrelated").unwrap();
        assert!(persist_verified_update_copy(
            &target,
            &transaction.recovery,
            &pending.previous_sha256,
            None,
        )
        .is_err());
        assert_eq!(std::fs::read(&transaction.recovery).unwrap(), b"unrelated");
        assert!(!transaction
            .check_recovery_copy(&pending.previous_sha256)
            .unwrap());
        persist_verified_update_copy(&target, &transaction.recovery, &pending.previous_sha256, None)
            .unwrap();
        assert_eq!(
            recovery_target(&transaction.recovery).as_deref(),
            Some(target.as_path())
        );
        replace_with_backup(&target, &transaction.staged, &transaction.backup).unwrap();
        std::fs::remove_file(&transaction.backup).unwrap();
        transaction
            .restore_from_recovery(&target, &transaction.recovery)
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(transaction.recovery.is_file());
        assert!(transaction.journal.is_file());
        let recovery = transaction.recovery.clone();
        let journal = transaction.journal.clone();
        drop(transaction);
        cleanup_resolved_update(&target);
        assert!(!recovery.exists());
        assert!(!journal.exists());
    }

    #[test]
    fn 更新结束时保留损坏恢复副本并释放固定路径() {
        let fixture = LongPathDirectory::new("update-damaged-recovery");
        let target = fixture.path.join("启动器.exe");
        let replacement = fixture.path.join("替换程序.exe");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&replacement, b"new").unwrap();
        let transaction = UpdateTransaction::lock(&target).unwrap();
        let pending = PendingUpdate {
            previous_sha256: oaoi_lib::file_sha256(&target).unwrap(),
            replacement_sha256: oaoi_lib::file_sha256(&replacement).unwrap(),
            confirmed: false,
        };
        std::fs::write(&transaction.recovery, b"damaged recovery").unwrap();
        transaction.save(&pending).unwrap();

        transaction.recover_previous(&target).unwrap();
        assert!(!transaction.journal.exists());
        assert!(!transaction.recovery.exists());
        let retained = std::fs::read_dir(&fixture.path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "damaged")
            })
            .unwrap();
        assert_eq!(std::fs::read(retained).unwrap(), b"damaged recovery");
        persist_verified_update_copy(&target, &transaction.recovery, &pending.previous_sha256, None)
            .unwrap();
        assert_eq!(std::fs::read(&transaction.recovery).unwrap(), b"old");
    }

    #[test]
    fn 独立恢复程序保留损坏备份并恢复旧版() {
        let fixture = LongPathDirectory::new("update-damaged-backup");
        let target = fixture.path.join("启动器.exe");
        let transaction = UpdateTransaction::lock(&target).unwrap();
        std::fs::write(&target, b"new").unwrap();
        std::fs::write(&transaction.recovery, b"old").unwrap();
        std::fs::write(&transaction.backup, b"damaged").unwrap();
        let pending = PendingUpdate {
            previous_sha256: oaoi_lib::file_sha256(&transaction.recovery).unwrap(),
            replacement_sha256: oaoi_lib::file_sha256(&target).unwrap(),
            confirmed: false,
        };
        transaction.save(&pending).unwrap();

        transaction
            .restore_from_recovery(&target, &transaction.recovery)
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(!transaction.backup.exists());
        drop(transaction);
        cleanup_resolved_update(&target);
        let retained = std::fs::read_dir(&fixture.path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "damaged")
            })
            .unwrap();
        assert_eq!(std::fs::read(retained).unwrap(), b"damaged");
    }

    #[test]
    fn 正常主程序可以归档损坏的旧版备份并结算更新() {
        for (target_contents, confirmed) in [(b"old", false), (b"new", true), (b"new", false)] {
            let fixture = LongPathDirectory::new("update-finish-damaged-backup");
            let target = fixture.path.join("启动器.exe");
            let transaction = UpdateTransaction::lock(&target).unwrap();
            std::fs::write(&target, b"old").unwrap();
            std::fs::write(&transaction.staged, b"new").unwrap();
            let state = PendingUpdate {
                previous_sha256: oaoi_lib::file_sha256(&target).unwrap(),
                replacement_sha256: oaoi_lib::file_sha256(&transaction.staged).unwrap(),
                confirmed,
            };
            std::fs::write(&target, target_contents).unwrap();
            std::fs::write(&transaction.backup, b"damaged").unwrap();
            transaction.save(&state).unwrap();

            let result = transaction.recover_previous(&target);
            assert_eq!(std::fs::read(&target).unwrap(), target_contents);
            if target_contents == b"new" && !confirmed {
                assert!(result.unwrap_err().contains("备份与更新事务不匹配"));
                assert!(transaction.journal.is_file());
                assert!(transaction.backup.is_file());
                continue;
            }
            result.unwrap();
            assert!(!transaction.journal.exists());
            assert!(!transaction.backup.exists());
            let retained = std::fs::read_dir(&fixture.path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "damaged")
                })
                .unwrap();
            assert_eq!(std::fs::read(retained).unwrap(), b"damaged");
        }
    }

    #[test]
    fn 重新打开中断的新版本仅在前端就绪后补交确认() {
        let fixture = LongPathDirectory::new("update-resume-health");
        let target = fixture.path.join("oaoi.exe");
        let transaction = UpdateTransaction::lock(&target).unwrap();
        std::fs::write(&target, b"new").unwrap();
        std::fs::write(&transaction.backup, b"old").unwrap();
        let pending = PendingUpdate {
            previous_sha256: oaoi_lib::file_sha256(&transaction.backup).unwrap(),
            replacement_sha256: oaoi_lib::file_sha256(&target).unwrap(),
            confirmed: false,
        };
        transaction.save(&pending).unwrap();
        let journal = transaction.journal.clone();
        let backup = transaction.backup.clone();
        assert!(PendingUpdate::needs_confirmation(&target).unwrap());
        finish_startup_update(&target, true).unwrap();
        assert!(journal.is_file());
        drop(transaction);
        finish_startup_update(&target, false).unwrap();
        assert!(journal.is_file());
        assert!(backup.is_file());
        assert!(PendingUpdate::needs_confirmation(&target).unwrap());
        finish_startup_update(&target, true).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!journal.exists());
        assert!(!backup.exists());
        assert!(!PendingUpdate::needs_confirmation(&target).unwrap());
    }

    #[test]
    fn 正常启动可归档损坏更新记录并解除账号写入等待() {
        if oaoi_lib::ensure_update_login_configured().is_err() {
            return;
        }
        let fixture = LongPathDirectory::new("update-damaged-journal");
        let target = fixture.path.join("启动器.exe");
        std::fs::write(&target, b"running").unwrap();
        let transaction = UpdateTransaction::lock(&target).unwrap();
        let files = [
            (transaction.staged.clone(), &b"staged"[..]),
            (transaction.backup.clone(), &b"previous"[..]),
            (transaction.recovery.clone(), &b"recovery"[..]),
            (transaction.journal.clone(), &b"{damage"[..]),
        ];
        for (path, bytes) in &files {
            std::fs::write(path, bytes).unwrap();
        }
        drop(transaction);

        assert!(PendingUpdate::needs_confirmation(&target).is_err());
        assert!(finish_startup_update(&target, false).is_err());
        assert!(files.iter().all(|(path, _)| path.is_file()));

        let warning = finish_startup_update(&target, true).unwrap().unwrap();
        assert!(warning.contains("已保留事务文件和备份"));
        assert!(!PendingUpdate::needs_confirmation(&target).unwrap());
        assert_eq!(std::fs::read(&target).unwrap(), b"running");
        let archived: Vec<_> = std::fs::read_dir(&fixture.path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        for (path, bytes) in files {
            assert!(!path.exists());
            let prefix = format!("{}.", path.file_name().unwrap().to_string_lossy());
            let retained = archived.iter().find(|entry| {
                let name = entry.file_name().unwrap().to_string_lossy();
                name.starts_with(&prefix) && name.ends_with(".damaged")
            }).unwrap();
            assert_eq!(std::fs::read(retained).unwrap(), bytes);
        }
    }

    #[test]
    fn 手动替换版本健康启动后保留旧事务并允许后续更新() {
        let fixture = LongPathDirectory::new("update-superseded");
        let target = fixture.path.join("oaoi.exe");
        let transaction = UpdateTransaction::lock(&target).unwrap();
        std::fs::write(&target, b"manual").unwrap();
        std::fs::write(&transaction.backup, b"old").unwrap();
        std::fs::write(&transaction.recovery, b"old").unwrap();
        std::fs::write(&transaction.staged, b"new").unwrap();
        transaction
            .save(&PendingUpdate {
                previous_sha256: oaoi_lib::file_sha256(&transaction.backup).unwrap(),
                replacement_sha256: oaoi_lib::file_sha256(&transaction.staged).unwrap(),
                confirmed: false,
            })
            .unwrap();
        let journal_contents = std::fs::read(&transaction.journal).unwrap();
        drop(transaction);

        finish_startup_update(&target, false).unwrap();
        let transaction = UpdateTransaction::lock(&target).unwrap();
        assert!(transaction.recover_previous(&target).is_err());
        drop(transaction);

        finish_startup_update(&target, true).unwrap();
        let transaction = UpdateTransaction::lock(&target).unwrap();
        transaction.recover_previous(&target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"manual");
        assert!(!transaction.journal.exists());
        assert!(!transaction.backup.exists());
        assert!(!transaction.recovery.exists());
        assert!(!transaction.staged.exists());
        let mut retained: Vec<_> = std::fs::read_dir(&fixture.path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|suffix| suffix == "superseded"))
            .map(|path| std::fs::read(path).unwrap())
            .collect();
        retained.sort();
        let mut expected = vec![b"old".to_vec(), b"old".to_vec(), b"new".to_vec(), journal_contents];
        expected.sort();
        assert_eq!(retained, expected);
    }

    #[test]
    fn 已写健康标记但进程提前退出仍判定失败() {
        use std::os::windows::process::CommandExt;
        let fixture = LongPathDirectory::new("update-health-exit");
        let marker = fixture.path.join("oaoi-update-ready");
        std::fs::write(&marker, b"ready").unwrap();
        for exit_code in [0, 7] {
            let mut child = std::process::Command::new("cmd.exe")
                .args(["/D", "/C", &format!("exit /b {exit_code}")])
                .creation_flags(0x08000000)
                .spawn()
                .unwrap();
            assert_eq!(child.wait().unwrap().code(), Some(exit_code));
            assert!(wait_for_update_health(&mut child, &marker)
                .unwrap_err()
                .contains("提前退出"));
        }
    }

    fn check_update_replace_and_restore(directory: &Path) {
        let target = directory.join("oaoi.exe");
        let downloaded = directory.join("新版下载.exe");
        let staged = directory.join("oaoi.exe.oaoi_update_staged");
        let backup = directory.join("oaoi.exe.oaoi_update_backup");
        assert!(!target.to_string_lossy().starts_with(r"\\?\"));
        std::fs::write(&target, b"old-launcher").unwrap();
        std::fs::write(&downloaded, b"new-launcher").unwrap();

        copy_with_retry(&downloaded, &staged, None).unwrap();
        replace_with_backup(&target, &staged, &backup).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new-launcher");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old-launcher");
        assert!(!staged.exists());

        restore_update_backup(&target, &backup).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old-launcher");
        assert!(!backup.exists());
        assert_eq!(std::fs::read(&downloaded).unwrap(), b"new-launcher");
    }

    #[test]
    fn 更新后缀超出路径限制时仍能替换和回滚() {
        let fixture = LongPathDirectory::with_minimum_length("update-boundary", 0);
        let root_length = fixture.path.as_os_str().encode_wide().count();
        assert!(
            root_length < 235,
            "测试临时目录过长，无法构造 245 字符的 EXE 路径"
        );
        let directory = fixture.path.join("界".repeat(235 - root_length));
        std::fs::create_dir(&directory).unwrap();
        assert_eq!(
            directory.join("oaoi.exe").as_os_str().encode_wide().count(),
            245
        );
        assert_eq!(
            directory
                .join("oaoi.exe.oaoi_update_staged")
                .as_os_str()
                .encode_wide()
                .count(),
            264
        );
        check_update_replace_and_restore(&directory);
    }

    #[test]
    fn 中文长路径更新可保留备份并恢复旧版本() {
        let fixture = LongPathDirectory::new("update-long");
        assert!(fixture.path.as_os_str().encode_wide().count() >= 280);
        check_update_replace_and_restore(&fixture.path);
    }
}
