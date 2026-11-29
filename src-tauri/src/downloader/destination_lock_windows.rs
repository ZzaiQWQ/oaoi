use crate::transaction_lock::LockError;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

pub(crate) const DIRECTORY_LOCK_NAME: &str = ".oaoi-download-directory.oaoi.dl";
const TARGET_LOCK_PREFIX: &str = ".oaoi-download-lock-";
const TARGET_LOCK_SUFFIX: &str = ".oaoi.dl";

const SYNCHRONIZE: u32 = 0x0010_0000;
const MUTEX_MODIFY_STATE: u32 = 1;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_ABANDONED: u32 = 0x80;
const WAIT_TIMEOUT: u32 = 0x102;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit_handle: i32,
}

struct SecurityDescriptor(*mut c_void);

impl SecurityDescriptor {
    fn shared() -> io::Result<Self> {
        // 多个 Windows 会话仅需要等待与释放，互斥句柄不会继承到子进程。
        let sddl = wide_null("D:(A;;0x00100001;;;AU)(A;;GA;;;SY)");
        let mut descriptor = std::ptr::null_mut();
        let result = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

#[derive(Debug)]
pub(super) struct DestinationMutex {
    handle: OwnedHandle,
    // Windows 互斥体只能由取得它的线程释放。
    _same_thread: std::marker::PhantomData<*mut ()>,
}

impl Drop for DestinationMutex {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.handle.as_raw_handle()) };
    }
}

pub(super) fn acquire(
    keys: &[String],
    mut check_wait: impl FnMut() -> Result<(), String>,
) -> Result<Vec<DestinationMutex>, String> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let error = |error| format!("无法锁定共享下载文件：{error}");
    let descriptor = SecurityDescriptor::shared().map_err(error)?;
    let attributes = SecurityAttributes {
        length: std::mem::size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.0,
        inherit_handle: 0,
    };
    let mut locks = Vec::with_capacity(keys.len());
    // 调用方已按文件身份排序。所有进程以相同顺序获取目标及辅助文件的锁。
    for key in keys {
        check_wait()?;
        let name = wide_null(&format!(
            "Global\\OAOI.Download.{:x}",
            Sha256::digest(key.as_bytes()),
        ));
        let raw = unsafe {
            CreateMutexExW(
                &attributes,
                name.as_ptr(),
                0,
                SYNCHRONIZE | MUTEX_MODIFY_STATE,
            )
        };
        if raw.is_null() {
            return Err(error(io::Error::last_os_error()));
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        loop {
            match unsafe { WaitForSingleObject(handle.as_raw_handle(), 200) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => break,
                WAIT_TIMEOUT => check_wait()?,
                _ => return Err(error(io::Error::last_os_error())),
            }
        }
        locks.push(DestinationMutex {
            handle,
            _same_thread: std::marker::PhantomData,
        });
    }
    Ok(locks)
}

pub(crate) fn is_lock_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == DIRECTORY_LOCK_NAME
        || lower
            .strip_prefix(TARGET_LOCK_PREFIX)
            .and_then(|tail| tail.strip_suffix(TARGET_LOCK_SUFFIX))
            .is_some_and(|tail| {
                tail.split_once('-').is_some_and(|(hash, case)| {
                    hash.len() == 64
                        && hash.bytes().all(|b| b.is_ascii_hexdigit())
                        && case.len() == 128
                        && case.bytes().all(|b| b == b'a')
                })
            })
}

fn family_base<'a>(mut name: &'a str, folded: bool) -> &'a str {
    static SUFFIXES: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    let suffixes = SUFFIXES.get_or_init(|| {
        crate::downloader::fs::managed_paths(Path::new("x"))
            .into_iter()
            .skip(1)
            .map(|path| {
                let suffix = path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .strip_prefix('x')
                    .unwrap()
                    .to_string();
                (suffix.to_ascii_uppercase(), suffix)
            })
            .collect()
    });
    while let Some(base) = suffixes.iter().find_map(|(upper, exact)| {
        name.strip_suffix(if folded {
            upper.as_str()
        } else {
            exact.as_str()
        })
    }) {
        name = base;
    }
    name
}

fn target_lock_name(name: &str) -> String {
    let folded = crate::instance::windows_ordinal_case_key(name);
    let hash = Sha256::digest(family_base(&folded, true).as_bytes());
    let exact = Sha256::digest(family_base(name, false).as_bytes());
    // 以物理目录的大小写规则计算锁键，区分敏感目录并合并文件别名。
    let case: String = exact[..16]
        .iter()
        .flat_map(|byte| (0..8).map(move |bit| if (byte >> bit) & 1 == 0 { 'a' } else { 'A' }))
        .collect();
    format!("{TARGET_LOCK_PREFIX}{hash:x}-{case}{TARGET_LOCK_SUFFIX}")
}

#[derive(Debug)]
pub(super) struct SharedLocks {
    _targets: Vec<File>,
    _directories: Vec<Arc<Mutex<Option<File>>>>,
}

fn directory_anchor(key: &str, path: &Path) -> Result<Arc<Mutex<Option<File>>>, LockError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    type Slot = Mutex<Option<File>>;
    static ANCHORS: OnceLock<Mutex<BTreeMap<String, Weak<Slot>>>> = OnceLock::new();
    let failed = || LockError::Failed("下载目录锁已损坏".into());
    let slot = {
        let mut anchors = ANCHORS
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| failed())?;
        if let Some(slot) = anchors.get(key).and_then(Weak::upgrade) {
            slot
        } else {
            anchors.retain(|_, entry| entry.strong_count() > 0);
            let slot = Arc::new(Mutex::new(None));
            anchors.insert(key.to_string(), Arc::downgrade(&slot));
            slot
        }
    };
    // 访问慢速 SMB 时只持有该目录的锁，其他卷的下载可继续获取自己的锚点。
    let mut current = slot.lock().map_err(|_| failed())?;
    if current.is_some() {
        drop(current);
        return Ok(slot);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).share_mode(7).custom_flags(0x0020_0000);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // 仅本次新建的整目录锚点在关闭时删除，旧版本留下的永久锚点保持原状。
            match options
                .write(true)
                .create_new(true)
                .custom_flags(0x0420_0000)
                .open(path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(LockError::Busy)
                }
                Err(error) => return Err(lock_error(path, error)),
            }
        }
        Err(error) => return Err(lock_error(path, error)),
    };
    let metadata = file.metadata().map_err(|error| lock_error(path, error))?;
    if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
        return Err(LockError::Failed(format!(
            "下载目录锁不是普通文件: {}",
            path.display()
        )));
    }
    *current = Some(file);
    drop(current);
    Ok(slot)
}

pub(super) fn acquire_shared(
    destinations: &[&Path],
    mut check_wait: impl FnMut() -> Result<(), String>,
) -> Result<SharedLocks, String> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut targets = BTreeMap::new();
    let mut legacy = BTreeMap::new();
    for dest in destinations {
        check_wait()?;
        crate::downloader::fs::ensure_managed_path_safe(dest)?;
        if crate::downloader::fs::managed_paths(dest)
            .iter()
            .any(|path| path.file_name().is_some_and(is_lock_name))
        {
            return Err("下载目标与共享目录的锁文件冲突".into());
        }
        let name = dest
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("下载目标缺少文件名")?;
        let parent = dest
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let directory = crate::instance::canonical_task_path(parent);
        let marker = directory.join(target_lock_name(name));
        crate::downloader::fs::prepare_parent(&marker)?;
        let directory_key = crate::mod_update::instance_directory_token(&directory)
            .ok()
            .flatten()
            .unwrap_or_else(|| crate::instance::normalized_path_task_key(&directory));
        let marker_key = crate::instance::normalized_path_task_key(&marker);
        let relative = marker_key
            .rsplit('/')
            .next()
            .unwrap_or(&marker_key)
            .to_string();
        targets
            .entry((directory_key.clone(), relative))
            .or_insert(marker);
        legacy
            .entry(directory_key)
            .or_insert_with(|| directory.join(DIRECTORY_LOCK_NAME));
    }
    loop {
        check_wait()?;
        let mut locks = SharedLocks {
            _targets: Vec::with_capacity(targets.len()),
            _directories: Vec::with_capacity(legacy.len()),
        };
        let attempt = (|| {
            for (key, path) in &legacy {
                locks._directories.push(directory_anchor(key, path)?);
            }
            for path in targets.values() {
                check_wait().map_err(LockError::Failed)?;
                // CREATE_NEW 不会删除同名已有文件。操作结束或启动器退出时 Windows 自动清除临时锁。
                let mut options = std::fs::OpenOptions::new();
                options
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .share_mode(0)
                    .custom_flags(0x0400_0000 | 0x0020_0000);
                match options.open(path) {
                    Ok(file) => locks._targets.push(file),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        // 活跃租约拒绝其他句柄；同名的普通用户文件须保留并报告冲突。
                        match std::fs::OpenOptions::new()
                            .read(true)
                            .share_mode(0)
                            .custom_flags(0x0020_0000)
                            .open(path)
                        {
                            Ok(_) => {
                                return Err(LockError::Failed(format!(
                                    "下载临时锁名称已被现有文件占用: {}",
                                    path.display()
                                )))
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                                return Err(LockError::Busy)
                            }
                            Err(error) => return Err(lock_error(path, error)),
                        }
                    }
                    Err(error) => return Err(lock_error(path, error)),
                }
            }
            Ok(())
        })();
        match attempt {
            Ok(()) => return Ok(locks),
            Err(LockError::Failed(error)) => return Err(error),
            Err(LockError::Busy) => {
                // 两台电脑可能按不同顺序访问同一组目标；重试之前释放全部已取得的租约。
                drop(locks);
                std::thread::sleep(Duration::from_millis(
                    40 + u64::from(rand::random::<u8>() % 20),
                ));
            }
        }
    }
}

fn lock_error(path: &Path, error: io::Error) -> LockError {
    // 错误 5 同时表示删除挂起和 ACL 拒绝，仅在删除挂起时等待释放。
    let delete_pending =
        error.raw_os_error() == Some(5) && unsafe { RtlGetLastNtStatus() } == 0xc0000056;
    if delete_pending || matches!(error.raw_os_error(), Some(32 | 33 | 303)) {
        LockError::Busy
    } else {
        LockError::Failed(format!("无法锁定共享下载文件 {}: {error}", path.display()))
    }
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexExW(
        attributes: *const SecurityAttributes,
        name: *const u16,
        flags: u32,
        access: u32,
    ) -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
    fn ReleaseMutex(handle: *mut c_void) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

#[link(name = "ntdll")]
extern "system" {
    fn RtlGetLastNtStatus() -> u32;
}

#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        descriptor: *const u16,
        revision: u32,
        output: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_paths::test_support::LongPathDirectory;

    fn short_wait() -> impl FnMut() -> Result<(), String> {
        let start = std::time::Instant::now();
        move || {
            if start.elapsed() > Duration::from_millis(200) {
                Err("取消锁等待".into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn 同一物理目录仅阻止重叠目标或辅助文件() {
        let fixture = LongPathDirectory::with_minimum_length("download-share-lock", 0);
        let jar = fixture.path.join("Ä.jar");
        let other = fixture.path.join("other.jar");
        let sidecar = crate::downloader::fs::partial_path(&fixture.path.join("ä.jar"));
        let held = acquire_shared(&[&jar], short_wait()).unwrap();
        let concurrent = acquire_shared(&[&other], short_wait()).unwrap();
        assert_eq!(
            acquire_shared(&[&sidecar], short_wait()).unwrap_err(),
            "取消锁等待"
        );
        drop(held);
        let third = fixture.path.join("third.jar");
        drop(acquire_shared(&[&third], short_wait()).unwrap());
        drop(concurrent);
        drop(acquire_shared(&[&jar, &sidecar], short_wait()).unwrap());
        assert_eq!(std::fs::read_dir(&fixture.path).unwrap().count(), 0);
    }

    #[test]
    fn 旧版整目录锁仍会阻止共享目标且所有辅助路径命中同一租约() {
        let fixture = LongPathDirectory::with_minimum_length("download-legacy-lock", 0);
        let jar = fixture.path.join("client.jar");
        let lock = fixture.path.join(DIRECTORY_LOCK_NAME);
        let first = acquire_shared(&[&jar], short_wait()).unwrap();
        assert!(matches!(
            crate::transaction_lock::try_open_process_lock(&lock),
            Err(LockError::Busy)
        ));
        drop(first);
        assert!(!lock.exists());
        let old = crate::transaction_lock::try_open_process_lock(&lock).unwrap();
        assert_eq!(
            acquire_shared(&[&jar], short_wait()).unwrap_err(),
            "取消锁等待"
        );
        drop(old);
        let new = acquire_shared(&[&jar], short_wait()).unwrap();
        assert!(matches!(
            crate::transaction_lock::try_open_process_lock(&lock),
            Err(LockError::Busy)
        ));
        for path in crate::downloader::fs::managed_paths(&jar) {
            assert_eq!(
                target_lock_name(path.file_name().unwrap().to_str().unwrap()),
                target_lock_name("client.jar")
            );
        }
        assert_ne!(
            target_lock_name("Client.jar"),
            target_lock_name("client.jar")
        );
        assert!(
            target_lock_name("Client.jar").eq_ignore_ascii_case(&target_lock_name("client.jar"))
        );
        drop(new);
        assert!(lock.is_file());
    }

    #[test]
    fn 物理目录区分大小写时两个不同目标可同时下载() {
        use std::os::windows::process::CommandExt;
        let fixture = LongPathDirectory::with_minimum_length("download-case-lock", 0);
        let directory = crate::instance::explorer_path(&fixture.path);
        let output = std::process::Command::new("fsutil.exe")
            .args(["file", "setCaseSensitiveInfo", &directory, "enable"])
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        if !output.status.success() {
            return;
        }
        let a = fixture.path.join("Case.jar");
        let b = fixture.path.join("case.jar");
        let first = acquire_shared(&[&a], short_wait()).unwrap();
        let second = acquire_shared(&[&b], short_wait()).unwrap();
        assert!(acquire_shared(&[&a], short_wait()).is_err());
        drop((first, second));
        assert_eq!(std::fs::read_dir(&fixture.path).unwrap().count(), 0);
    }

    #[test]
    fn 本机行政共享盘符与_unc_访问同一下载目标互斥() {
        let fixture = LongPathDirectory::with_minimum_length("download-unc-lock", 0);
        let Some(remote) = crate::windows_paths::test_support::unc_alias(&fixture.path) else {
            eprintln!("本机行政共享不可访问，跳过 UNC 验证");
            return;
        };
        let local = fixture.path.join("cache.jar");
        let remote = remote.join("cache.jar");
        for (first, second) in [(&local, &remote), (&remote, &local)] {
            let held = acquire_shared(&[first], short_wait()).unwrap();
            assert_eq!(
                acquire_shared(&[second], short_wait()).unwrap_err(),
                "取消锁等待"
            );
            drop(held);
        }
        drop(acquire_shared(&[&local, &remote], short_wait()).unwrap());
        assert_eq!(std::fs::read_dir(&fixture.path).unwrap().count(), 0);
        eprintln!("已验证本机盘符与 UNC 的 SMB 租约");
    }
}
