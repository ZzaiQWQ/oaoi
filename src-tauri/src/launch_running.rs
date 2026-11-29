//! Windows 实例的跨进程运行租约，兼容旧版 PID 记录。

use crate::downloader::fs::ensure_managed_path_safe;
use crate::instance::{relative_task_scope, resolve_game_dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Child;

const RECORD_VERSION: u32 = 2;
const MAX_RECORD_BYTES: u64 = 16 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ProcessIdentity {
    pid: u32,
    created_at: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ProcessState {
    Preparing { owner: ProcessIdentity },
    Spawning { owner: ProcessIdentity },
    Running { process: ProcessIdentity },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Record {
    version: u32,
    instance_key: String,
    registration_id: u64,
    process: ProcessState,
}

pub(super) struct Registration {
    path: PathBuf,
    record: Record,
    spawn_cancelled: bool,
    lease: Option<File>,
}

fn lock_record(path: &Path, create_parent: bool) -> Result<Option<File>, String> {
    let lock_path = path.with_extension("lock");
    ensure_managed_path_safe(&lock_path)?;
    if create_parent {
        crate::downloader::fs::prepare_parent(&lock_path)?;
    } else {
        ensure_managed_path_safe(path)?;
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("检查运行记录失败: {error}")),
            Ok(_) => {}
        }
    }
    // 保留锁文件，使用 Windows 独占打开协调跨会话读写。
    let started = std::time::Instant::now();
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .share_mode(0)
            .open(&lock_path)
        {
            Ok(file) => return Ok(Some(file)),
            Err(error) if !create_parent && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(error)
                if matches!(error.raw_os_error(), Some(32 | 33))
                    && started.elapsed() < std::time::Duration::from_secs(1) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => {
                return Err(format!(
                    "无法锁定游戏运行记录，请稍后重试: {} ({})",
                    error,
                    path.display()
                ))
            }
        }
    }
}

fn record_path(game_dir: &str, task_key: &str) -> PathBuf {
    // 放在实例之外，避免实例导出带走本机进程信息。
    resolve_game_dir(game_dir)
        .join("launcher-data")
        .join("running-games")
        .join(format!(
            "v2-{:x}.json",
            Sha256::digest(relative_task_scope(task_key).as_bytes())
        ))
}

fn read_record(path: &Path, task_key: &str) -> Result<Option<Record>, String> {
    let record = read_record_any(path)?;
    if record.as_ref().is_some_and(|record| {
        let expected = if record.version == 1 {
            task_key
        } else {
            relative_task_scope(task_key)
        };
        record.instance_key != expected
    }) {
        return Err(format!("游戏运行记录与实例不匹配: {}", path.display()));
    }
    Ok(record)
}

fn read_record_any(path: &Path) -> Result<Option<Record>, String> {
    ensure_managed_path_safe(path)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取游戏运行记录失败: {}", error)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取游戏运行记录失败: {}", error))?;
    let record = (bytes.len() as u64 <= MAX_RECORD_BYTES)
        .then(|| serde_json::from_slice::<Record>(&bytes).ok())
        .flatten()
        .filter(|record| matches!(record.version, 1 | RECORD_VERSION));
    let Some(record) = record else {
        return Err(format!(
            "游戏运行记录损坏或不匹配，无法确认实例是否在运行；请关闭该实例的游戏后移除记录再试: {}",
            path.display()
        ));
    };
    let identity = match &record.process {
        ProcessState::Preparing { owner } | ProcessState::Spawning { owner } => owner,
        ProcessState::Running { process } => process,
    };
    if identity.pid == 0 || identity.created_at == 0 {
        return Err(format!("游戏运行记录中的进程信息无效: {}", path.display()));
    }
    Ok(Some(record))
}

fn remove_matching(path: &Path, record: &Record) -> Result<(), String> {
    if read_record(path, &record.instance_key)?.as_ref() != Some(record) {
        return Ok(());
    }
    ensure_managed_path_safe(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("清理已退出游戏的运行记录失败: {}", error)),
    }
}

pub(super) fn is_running(game_dir: &str, task_key: &str) -> Result<bool, String> {
    let path = record_path(game_dir, task_key);
    let Some(_lock) = lock_record(&path, false)? else {
        return Ok(false);
    };
    is_running_at(&path, task_key)
}

fn is_running_at(path: &Path, task_key: &str) -> Result<bool, String> {
    let Some(record) = read_record(path, task_key)? else {
        return Ok(false);
    };
    let running = if record.version == RECORD_VERSION {
        let held = lease_is_held(path)?;
        if !held && matches!(record.process, ProcessState::Spawning { .. }) {
            return Err(format!(
                "上次启动在登记游戏进程时中断；请关闭该实例的游戏后移除运行记录再试: {}",
                path.display()
            ));
        }
        held
    } else {
        legacy_process_running(&record, path)?
    };
    if !running {
        remove_matching(path, &record)?;
    }
    Ok(running)
}

fn lease_is_held(path: &Path) -> Result<bool, String> {
    let lease = path.with_extension("lease");
    ensure_managed_path_safe(&lease)?;
    // 共享文件服务端直接报告占用，不需要按本机进程表解释其他电脑的 PID。
    match OpenOptions::new()
        .read(true)
        .share_mode(0)
        .custom_flags(0x0020_0000)
        .open(&lease)
    {
        Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => Ok(true),
        Err(error) => Err(format!("无法确认游戏运行租约 {}: {error}", lease.display())),
        Ok(_) => Ok(false),
    }
}

fn legacy_process_running(record: &Record, path: &Path) -> Result<bool, String> {
    Ok(match &record.process {
        ProcessState::Preparing { owner } => owner.is_running()?,
        ProcessState::Running { process } => process.is_running()?,
        ProcessState::Spawning { owner } => {
            if !owner.is_running()? {
                // spawn 与登记 PID 之间突然退出时，不能证明 Java 尚未创建。
                return Err(format!(
                    "上次启动在登记游戏进程时中断；请关闭该实例的游戏后移除运行记录再试: {}",
                    path.display()
                ));
            }
            true
        }
    })
}

pub(super) fn legacy_running(game_dir: &str, keys: &[&str]) -> Result<bool, String> {
    let folder = resolve_game_dir(game_dir)
        .join("launcher-data")
        .join("running-games");
    ensure_managed_path_safe(&folder)?;
    let entries = match fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("读取旧版运行记录失败: {error}")),
    };
    let direct_names: Vec<_> = keys
        .iter()
        .map(|key| format!("{:x}.json", Sha256::digest(key.as_bytes())))
        .collect();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        if stem.len() != 64 || !stem.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        let direct = direct_names.iter().any(|direct| name == direct.as_str());
        let record = match read_record_any(&path) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(error) if direct => return Err(error),
            Err(_) => continue,
        };
        if !direct
            && !keys
                .iter()
                .any(|key| relative_task_scope(key) == relative_task_scope(&record.instance_key))
        {
            continue;
        }
        let Some(_guard) = lock_record(&path, false)? else {
            continue;
        };
        if read_record(&path, &record.instance_key)?.as_ref() != Some(&record) {
            return Err("旧版游戏运行记录已变化，请重试".into());
        }
        if record.version != 1
            || format!("{:x}", Sha256::digest(record.instance_key.as_bytes())) != stem
        {
            return Err(format!("旧版游戏运行记录损坏: {}", path.display()));
        }
        // 第一版记录没有宿主或租约。只有本机绝对路径的历史记录能用本机 PID 回收。
        if !direct || is_network_root(&folder) {
            return Err(format!(
                "共享目录中有旧版启动器的游戏运行记录，请在原电脑确认游戏已退出并清理记录: {}",
                path.display()
            ));
        }
        if legacy_process_running(&record, &path)? {
            return Ok(true);
        }
        remove_matching(&path, &record)?;
    }
    Ok(false)
}

fn is_network_root(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let path = crate::instance::canonical_task_path(path);
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                let root = [u16::from(letter), u16::from(b':'), 92, 0];
                matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 0 | 1 | 4)
            }
            _ => true,
        },
        _ => true,
    }
}

fn write_new(path: &Path, record: &Record) -> Result<(), String> {
    ensure_managed_path_safe(path)?;
    let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        // 写入和读取使用同一上限，不能留下本程序自己也无法读取的占位。
        return Err(format!(
            "游戏路径信息过长，请缩短游戏目录后重试: {}",
            path.display()
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("创建游戏运行记录失败: {}", error))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        drop(file);
        if ensure_managed_path_safe(path).is_ok() {
            let _ = fs::remove_file(path);
        }
        return Err(format!("保存游戏运行记录失败: {}", error));
    }
    Ok(())
}

impl Registration {
    pub(super) fn reserve(game_dir: &str, task_key: &str) -> Result<Self, String> {
        let path = record_path(game_dir, task_key);
        let _lock = lock_record(&path, true)?;
        if is_running_at(&path, task_key)? {
            return Err("该实例已在运行，请勿重复启动".to_string());
        }
        let lease_path = path.with_extension("lease");
        let lease = crate::transaction_lock::try_open_process_lock(&lease_path).map_err(
            |error| match error {
                crate::transaction_lock::LockError::Busy => {
                    "该实例的游戏仍持有运行租约".to_string()
                }
                crate::transaction_lock::LockError::Failed(error) => error,
            },
        )?;
        let record = Record {
            version: RECORD_VERSION,
            instance_key: relative_task_scope(task_key).to_string(),
            registration_id: rand::random(),
            process: ProcessState::Preparing {
                owner: ProcessIdentity::from_handle(std::process::id(), unsafe {
                    GetCurrentProcess()
                })?,
            },
        };
        let temporary = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
        write_new(&temporary, &record)?;
        // 进程在首次写入中止时，截断的暂存文件不会阻塞下次登记。
        if let Err(error) = crate::windows_paths::move_path_to_vacant_name(&temporary, &path) {
            if ensure_managed_path_safe(&temporary).is_ok() {
                let _ = fs::remove_file(&temporary);
            }
            return Err(format!("发布游戏运行记录失败: {}", error));
        }
        Ok(Self {
            path,
            record,
            spawn_cancelled: false,
            lease: Some(lease),
        })
    }

    fn replace_state(&mut self, process: ProcessState) -> Result<(), String> {
        let _lock = lock_record(&self.path, true)?;
        let next = Record {
            process,
            ..self.record.clone()
        };
        let temp = self
            .path
            .with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
        write_new(&temp, &next)?;
        let result = (|| {
            if read_record(&self.path, &self.record.instance_key)?.as_ref() != Some(&self.record) {
                return Err("游戏运行记录已变化，已停止启动".to_string());
            }
            ensure_managed_path_safe(&temp)?;
            ensure_managed_path_safe(&self.path)?;
            // 同目录原子替换；写入失败时旧状态仍可阻止误删实例。
            crate::downloader::fs::replace_file_atomically(&temp, &self.path)
                .map_err(|error| format!("更新游戏运行记录失败: {}", error))?;
            self.record = next;
            Ok(())
        })();
        if result.is_err() && ensure_managed_path_safe(&temp).is_ok() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    pub(super) fn prepare_spawn(&mut self) -> Result<(), String> {
        let ProcessState::Preparing { owner } = &self.record.process else {
            return Err("游戏进程启动登记状态无效".to_string());
        };
        self.replace_state(ProcessState::Spawning {
            owner: owner.clone(),
        })
    }

    pub(super) fn attach(&mut self, child: &Child) -> Result<(), String> {
        // 使用 Child 已持有的句柄，游戏极速退出时也能读取创建时间。
        let process = ProcessIdentity::from_handle(child.id(), child.as_raw_handle())?;
        let lease = self.lease.as_ref().ok_or("游戏运行租约已失效")?;
        let mut child_lease = std::ptr::null_mut();
        // 将独占租约交给 Java，启动器退出后仍由游戏进程持有。
        // 游戏进程内的副本无读写权限，进程退出后由系统关闭。
        let copied = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                lease.as_raw_handle(),
                child.as_raw_handle(),
                &mut child_lease,
                0,
                0,
                0,
            )
        };
        if copied == 0 {
            let error = std::io::Error::last_os_error();
            if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } != 0 {
                return Err(format!("将运行租约交给游戏进程失败: {error}"));
            }
        }
        self.replace_state(ProcessState::Running { process })?;
        drop(self.lease.take());
        Ok(())
    }

    pub(super) fn cancel_spawn(&mut self) {
        self.spawn_cancelled = true;
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _lock = match lock_record(&self.path, false) {
            Ok(Some(lock)) => lock,
            Ok(None) => return,
            Err(error) => {
                eprintln!("[launch] {}", error);
                return;
            }
        };
        let safe_to_remove = match &self.record.process {
            ProcessState::Preparing { .. } => true,
            ProcessState::Spawning { .. } => self.spawn_cancelled,
            ProcessState::Running { .. } => lease_is_held(&self.path).is_ok_and(|held| !held),
        };
        // 等待失败或提前析构时保留仍存活进程的记录，下一次启动器继续接管保护。
        if safe_to_remove {
            if let Err(error) = remove_matching(&self.path, &self.record) {
                eprintln!("[launch] {}", error);
            }
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}

struct ProcessHandle(*mut c_void);

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl ProcessHandle {
    fn open(pid: u32) -> Result<Option<Self>, String> {
        let handle = unsafe { OpenProcess(0x0010_1000, 0, pid) };
        if !handle.is_null() {
            return Ok(Some(Self(handle)));
        }
        let error = std::io::Error::last_os_error();
        // ERROR_INVALID_PARAMETER 表示 PID 已不存在；权限错误不能当成退出。
        if error.raw_os_error() == Some(87) {
            Ok(None)
        } else {
            Err(format!("无法确认进程 {} 的运行状态: {}", pid, error))
        }
    }

    fn is_running(&self) -> Result<bool, String> {
        match unsafe { WaitForSingleObject(self.0, 0) } {
            0 => Ok(false),
            0x102 => Ok(true),
            _ => Err(format!(
                "检查进程退出状态失败: {}",
                std::io::Error::last_os_error()
            )),
        }
    }
}

pub(super) fn pid_was_running_when(pid: u32, time: std::time::SystemTime) -> Result<bool, String> {
    let Some(handle) = ProcessHandle::open(pid)? else {
        return Ok(false);
    };
    let identity = ProcessIdentity::from_handle(pid, handle.0)?;
    let since_epoch = time
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| format!("安装标记时间无效: {error}"))?;
    // FILETIME 从 1601 年起按 100 纳秒计数，排除安装结束后复用同一 PID 的进程。
    const UNIX_EPOCH_FILE_TIME: u128 = 116_444_736_000_000_000;
    let existed =
        u128::from(identity.created_at) <= UNIX_EPOCH_FILE_TIME + since_epoch.as_nanos() / 100;
    Ok(existed && handle.is_running()?)
}

impl ProcessIdentity {
    fn from_handle(pid: u32, handle: *mut c_void) -> Result<Self, String> {
        let (mut created, mut exited, mut kernel, mut user) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
            == 0
        {
            return Err(format!(
                "读取游戏进程创建时间失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            pid,
            created_at: (u64::from(created.high) << 32) | u64::from(created.low),
        })
    }

    fn is_running(&self) -> Result<bool, String> {
        let Some(handle) = ProcessHandle::open(self.pid)? else {
            return Ok(false);
        };
        if Self::from_handle(self.pid, handle.0)?.created_at != self.created_at {
            return Ok(false);
        }
        handle.is_running()
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn DuplicateHandle(
        source_process: *mut c_void,
        source: *mut c_void,
        target_process: *mut c_void,
        target: *mut *mut c_void,
        access: u32,
        inherit: i32,
        options: u32,
    ) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn GetProcessTimes(
        handle: *mut c_void,
        created: *mut FileTime,
        exited: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, timeout: u32) -> u32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

#[cfg(test)]
pub(super) mod test_support {
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    pub(in crate::launch) struct TestProcess(pub(in crate::launch) Child);

    impl TestProcess {
        pub(in crate::launch) fn new() -> Self {
            // set /p 等待管道输入，不创建孙进程，退出清理也不会遗留后台命令。
            let child = Command::new("cmd.exe")
                .args(["/D", "/C", "set /p oaoi_test_input="])
                .creation_flags(0x08000000)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            Self(child)
        }

        pub(in crate::launch) fn stop(&mut self) {
            let _ = self.0.kill();
            self.0.wait().unwrap();
        }
    }

    impl Drop for TestProcess {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::LaunchFileTestDir;
    use super::*;
    use crate::instance::scoped_task_key;
    use test_support::TestProcess;

    fn fixture_registration(fixture: &LaunchFileTestDir) -> (String, String, Registration) {
        let game_dir = fixture.0.to_string_lossy().into_owned();
        let task_key = scoped_task_key(&game_dir, "测试实例");
        let registration = Registration::reserve(&game_dir, &task_key).unwrap();
        (game_dir, task_key, registration)
    }

    #[test]
    fn 首次登记遗留的暂存记录不会阻塞下次启动() {
        let fixture = LaunchFileTestDir::new();
        let game_dir = fixture.0.to_string_lossy();
        let task_key = scoped_task_key(&game_dir, "测试实例");
        let path = record_path(&game_dir, &task_key);
        let interrupted = path.with_extension("1234567890123456.tmp");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&interrupted, b"{").unwrap();

        let registration = Registration::reserve(&game_dir, &task_key).unwrap();
        assert_eq!(
            read_record(&path, &task_key).unwrap(),
            Some(registration.record.clone())
        );
        assert_eq!(fs::read(&interrupted).unwrap(), b"{");
    }

    fn write_legacy(game_dir: &str, task_key: &str, process: ProcessState) -> PathBuf {
        let path = record_path(game_dir, task_key)
            .with_file_name(format!("{:x}.json", Sha256::digest(task_key.as_bytes())));
        write_new(
            &path,
            &Record {
                version: 1,
                registration_id: 1,
                instance_key: task_key.into(),
                process,
            },
        )
        .unwrap();
        path
    }

    #[test]
    fn windows_旧版运行记录按创建时间识别_pid_复用() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, registration) = fixture_registration(&fixture);
        drop(registration);
        let process = TestProcess::new();
        let mut reused =
            ProcessIdentity::from_handle(process.0.id(), process.0.as_raw_handle()).unwrap();
        reused.created_at += 1;
        let path = write_legacy(
            &game_dir,
            &task_key,
            ProcessState::Running { process: reused },
        );
        assert!(!legacy_running(&game_dir, &[&task_key]).unwrap());
        assert!(!path.exists());
        assert!(
            ProcessIdentity::from_handle(process.0.id(), process.0.as_raw_handle())
                .unwrap()
                .is_running()
                .unwrap()
        );
    }

    #[test]
    fn windows_旧版启动准备阶段宿主消失后可自动恢复() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, registration) = fixture_registration(&fixture);
        drop(registration);
        let mut process = TestProcess::new();
        let owner =
            ProcessIdentity::from_handle(process.0.id(), process.0.as_raw_handle()).unwrap();
        write_legacy(&game_dir, &task_key, ProcessState::Preparing { owner });
        assert!(legacy_running(&game_dir, &[&task_key]).unwrap());
        process.stop();
        assert!(!legacy_running(&game_dir, &[&task_key]).unwrap());
    }

    #[test]
    fn windows_spawn_中断保留保护而明确失败可以清理() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, mut registration) = fixture_registration(&fixture);
        let mut process = TestProcess::new();
        let owner =
            ProcessIdentity::from_handle(process.0.id(), process.0.as_raw_handle()).unwrap();
        registration
            .replace_state(ProcessState::Spawning { owner })
            .unwrap();
        let path = registration.path.clone();
        process.stop();
        drop(registration);
        let error = is_running(&game_dir, &task_key).unwrap_err();
        assert!(error.contains("登记游戏进程时中断"));
        assert!(error.contains(&path.display().to_string()));
        assert!(path.exists());

        let other = LaunchFileTestDir::new();
        let (game_dir, task_key, mut registration) = fixture_registration(&other);
        registration.prepare_spawn().unwrap();
        registration.cancel_spawn();
        drop(registration);
        assert!(!is_running(&game_dir, &task_key).unwrap());
    }

    #[test]
    fn windows_运行记录写失败保留旧阶段且不清活跃保护() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, mut registration) = fixture_registration(&fixture);
        registration.prepare_spawn().unwrap();
        let process = TestProcess::new();
        let mut permissions = fs::metadata(&registration.path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&registration.path, permissions.clone()).unwrap();
        let result = registration.attach(&process.0);
        permissions.set_readonly(false);
        fs::set_permissions(&registration.path, permissions).unwrap();
        assert!(result.is_err());
        assert!(matches!(
            read_record(&registration.path, &task_key)
                .unwrap()
                .unwrap()
                .process,
            ProcessState::Spawning { .. }
        ));
        drop(registration);
        assert!(is_running(&game_dir, &task_key).unwrap());
    }

    #[test]
    fn windows_损坏和过大运行记录均不放行() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, registration) = fixture_registration(&fixture);
        let path = registration.path.clone();
        drop(registration);
        for bytes in [
            b"{broken".to_vec(),
            vec![b' '; MAX_RECORD_BYTES as usize + 1],
        ] {
            fs::write(&path, bytes).unwrap();
            assert!(is_running(&game_dir, &task_key).is_err());
            assert!(Registration::reserve(&game_dir, &task_key).is_err());
        }
    }

    #[test]
    fn windows_超长运行记录在创建文件前拒绝写入() {
        let fixture = LaunchFileTestDir::new();
        let (_, _, registration) = fixture_registration(&fixture);
        let mut oversized = registration.record.clone();
        oversized.instance_key = "中文路径".repeat(MAX_RECORD_BYTES as usize);
        let path = registration.path.with_extension("oversized.json");
        assert!(write_new(&path, &oversized)
            .unwrap_err()
            .contains("路径信息过长"));
        assert!(!path.exists());
        assert_eq!(
            read_record(&registration.path, &registration.record.instance_key)
                .unwrap()
                .unwrap(),
            registration.record
        );
    }

    #[test]
    fn windows_运行记录实例键不匹配时不放行() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, registration) = fixture_registration(&fixture);
        let mut record = registration.record.clone();
        record.instance_key.push('x');
        fs::write(&registration.path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(is_running(&game_dir, &task_key).is_err());
    }

    #[test]
    fn windows_旧登记释放不能删除替换后的新记录() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, mut registration) = fixture_registration(&fixture);
        let mut newer = registration.record.clone();
        newer.registration_id = newer.registration_id.wrapping_add(1);
        fs::write(&registration.path, serde_json::to_vec(&newer).unwrap()).unwrap();
        let path = registration.path.clone();
        let _new_lease = registration.lease.take();
        drop(registration);
        assert_eq!(read_record(&path, &task_key).unwrap().unwrap(), newer);
        assert!(is_running(&game_dir, &task_key).unwrap());
    }

    #[test]
    fn 共享根目录别名使用游戏子进程持有的同一租约() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, mut registration) = fixture_registration(&fixture);
        let alias = format!(
            "//other-host/share{}{}",
            char::from(31),
            relative_task_scope(&task_key)
        );
        let mut child = TestProcess::new();
        registration.prepare_spawn().unwrap();
        registration.attach(&child.0).unwrap();
        assert_eq!(
            record_path(&game_dir, &task_key),
            record_path(&game_dir, &alias)
        );
        drop(registration);
        assert!(is_running(&game_dir, &alias).unwrap());
        assert!(Registration::reserve(&game_dir, &alias).is_err());
        child.stop();
        assert!(!is_running(&game_dir, &alias).unwrap());
    }

    #[test]
    fn 实际_unc_客户端可识别本机游戏直至子进程退出() {
        let fixture = LaunchFileTestDir::new();
        let Some(unc) = crate::windows_paths::test_support::unc_alias(&fixture.0) else {
            return;
        };
        let (game_dir, task_key, mut registration) = fixture_registration(&fixture);
        let unc = unc.to_str().unwrap();
        let remote = scoped_task_key(unc, "测试实例");
        assert_ne!(remote, task_key);
        let mut child = TestProcess::new();
        registration.prepare_spawn().unwrap();
        registration.attach(&child.0).unwrap();
        drop(registration);
        assert!(is_running(unc, &remote).unwrap());
        assert!(Registration::reserve(unc, &remote).is_err());
        child.stop();
        assert!(!is_running(unc, &remote).unwrap());
        assert!(!is_running(&game_dir, &task_key).unwrap());
        eprintln!("已验证游戏进程保留实际 UNC 运行租约");
    }

    #[test]
    fn 其他挂载路径的旧记录不会按本机已退出的_pid_删除() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, registration) = fixture_registration(&fixture);
        drop(registration);
        let foreign = format!(
            "//other-host/share{}{}",
            char::from(31),
            relative_task_scope(&task_key)
        );
        let path = write_legacy(
            &game_dir,
            &foreign,
            ProcessState::Running {
                process: ProcessIdentity {
                    pid: 12,
                    created_at: 1,
                },
            },
        );
        assert!(legacy_running(&game_dir, &[&task_key])
            .unwrap_err()
            .contains("原电脑"));
        assert!(path.is_file());
    }

    #[test]
    fn windows_运行记录独占锁阻止并发读改删() {
        let fixture = LaunchFileTestDir::new();
        let (game_dir, task_key, registration) = fixture_registration(&fixture);
        let lock = lock_record(&registration.path, false).unwrap().unwrap();
        assert!(is_running(&game_dir, &task_key).is_err());
        assert!(Registration::reserve(&game_dir, &task_key).is_err());
        drop(lock);
        assert!(is_running(&game_dir, &task_key).unwrap());
    }

    #[test]
    fn windows_取消启动清理会等待短暂文件锁且不留下误锁() {
        for spawning in [false, true] {
            let fixture = LaunchFileTestDir::new();
            let (game_dir, task_key, mut registration) = fixture_registration(&fixture);
            if spawning {
                registration.prepare_spawn().unwrap();
                registration.cancel_spawn();
            }
            let lock = lock_record(&registration.path, false).unwrap().unwrap();
            let release = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                drop(lock);
            });
            drop(registration);
            release.join().unwrap();
            assert!(!is_running(&game_dir, &task_key).unwrap());
            let _next = Registration::reserve(&game_dir, &task_key).unwrap();
        }
    }

    #[test]
    fn windows_运行记录拒绝联接父目录且不修改外部文件() {
        use std::os::windows::process::CommandExt;
        let fixture = LaunchFileTestDir::new();
        let game_dir = fixture.0.to_string_lossy();
        let root = resolve_game_dir(&game_dir);
        fs::create_dir_all(&root).unwrap();
        let outside = fixture.0.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("sentinel"), b"original").unwrap();
        let link = root.join("launcher-data");
        let link_text = link.to_string_lossy();
        let outside_text = outside.to_string_lossy();
        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link_text.strip_prefix(r"\\?\").unwrap_or(&link_text))
            .arg(outside_text.strip_prefix(r"\\?\").unwrap_or(&outside_text))
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(output.status.success(), "创建测试联接失败: {:?}", output);
        let task_key = scoped_task_key(&game_dir, "测试实例");
        let reserve = Registration::reserve(&game_dir, &task_key);
        let running = is_running(&game_dir, &task_key);
        // 先移除本测试创建的联接，避免测试目录的递归清理经过它。
        fs::remove_dir(&link).unwrap();
        assert!(reserve.is_err());
        assert!(running.is_err());
        assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"original");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn windows_运行记录父目录为文件时拒绝创建() {
        let fixture = LaunchFileTestDir::new();
        let game_dir = fixture.0.to_string_lossy();
        fs::create_dir_all(resolve_game_dir(&game_dir)).unwrap();
        fs::write(
            resolve_game_dir(&game_dir).join("launcher-data"),
            b"existing",
        )
        .unwrap();
        let task_key = scoped_task_key(&game_dir, "测试实例");
        assert!(Registration::reserve(&game_dir, &task_key).is_err());
        assert_eq!(
            fs::read(resolve_game_dir(&game_dir).join("launcher-data")).unwrap(),
            b"existing"
        );
    }
}
