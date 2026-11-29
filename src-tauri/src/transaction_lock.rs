use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, TryLockError};

#[derive(Debug)]
pub(crate) enum LockError {
    Busy,
    Failed(String),
}

pub(crate) struct TransactionLock {
    local: Mutex<()>,
    #[cfg(windows)]
    paths: Vec<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct TransactionGuard<'a> {
    #[cfg(windows)]
    _files: Vec<std::fs::File>,
    _local: MutexGuard<'a, ()>,
}

impl TransactionLock {
    pub(crate) fn new(path: PathBuf) -> Self {
        #[cfg(not(windows))]
        let _ = path;
        Self {
            local: Mutex::new(()),
            #[cfg(windows)]
            paths: vec![path],
        }
    }

    #[cfg(windows)]
    pub(crate) fn with_legacy_path(mut self, path: PathBuf) -> Self {
        self.paths.push(path);
        self
    }

    pub(crate) fn lock(&self) -> Result<TransactionGuard<'_>, String> {
        let local = self.local.lock().map_err(|_| "文件事务锁已损坏")?;
        Ok(TransactionGuard {
            #[cfg(windows)]
            _files: self
                .paths
                .iter()
                .map(|path| lock_process_file(path, || Ok(())))
                .collect::<Result<_, _>>()?,
            _local: local,
        })
    }

    pub(crate) fn is_busy(&self) -> Result<bool, String> {
        let _local = match self.local.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(true),
            Err(TryLockError::Poisoned(_)) => return Err("文件事务锁已损坏".into()),
        };
        #[cfg(windows)]
        for path in &self.paths {
            match open_process_lock(path, false) {
                Ok(_) => {}
                Err(LockError::Busy) => return Ok(true),
                Err(LockError::Failed(message)) => return Err(message),
            }
        }
        Ok(false)
    }

    pub(crate) fn try_lock(&self) -> Result<TransactionGuard<'_>, LockError> {
        let local = self.local.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => LockError::Busy,
            TryLockError::Poisoned(_) => LockError::Failed("文件事务锁已损坏".to_string()),
        })?;
        Ok(TransactionGuard {
            #[cfg(windows)]
            _files: self
                .paths
                .iter()
                .map(|path| {
                    crate::downloader::fs::prepare_parent(path).map_err(LockError::Failed)?;
                    try_open_process_lock(path)
                })
                .collect::<Result<_, _>>()?,
            _local: local,
        })
    }
}

#[cfg(windows)]
pub(crate) fn lock_process_file(
    path: &std::path::Path,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<std::fs::File, String> {
    check()?;
    crate::downloader::fs::prepare_parent(path)?;
    loop {
        check()?;
        match try_open_process_lock(path) {
            Ok(file) => return Ok(file),
            Err(LockError::Busy) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(LockError::Failed(message)) => return Err(message),
        }
    }
}

#[cfg(windows)]
pub(crate) fn try_open_process_lock(path: &std::path::Path) -> Result<std::fs::File, LockError> {
    open_process_lock(path, true)?.ok_or_else(|| LockError::Failed("未能取得文件事务锁".into()))
}

#[cfg(windows)]
fn open_process_lock(path: &std::path::Path, acquire: bool) -> Result<Option<std::fs::File>, LockError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    crate::downloader::fs::ensure_managed_path_safe(path).map_err(LockError::Failed)?;
    let failed = |error| LockError::Failed(format!("无法锁定文件事务 {}：{error}", path.display()));
    // 列表探测以只读共享方式打开已有锁文件。
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(acquire)
        .create(acquire)
        .share_mode(if acquire { 0 } else { 7 })
        .custom_flags(0x0020_0000)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => return Err(LockError::Busy),
        Err(error) if !acquire && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    let metadata = file.metadata().map_err(failed)?;
    if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
        return Err(LockError::Failed(format!(
            "文件事务锁路径无效：{}",
            path.display()
        )));
    }
    Ok(Some(file))
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    use crate::windows_paths::test_support::LongPathDirectory;

    #[test]
    fn 独立事务锁对象不能同时打开同一个共享锁文件() {
        let fixture = LongPathDirectory::new("transaction-lock");
        let path = fixture.path.join("事务.lock");
        let first = TransactionLock::new(path.clone());
        let other = TransactionLock::new(path.clone());
        assert!(!other.is_busy().unwrap());
        assert!(!path.exists());
        let guard = first.lock().unwrap();
        assert!(other.is_busy().unwrap());
        assert!(matches!(other.try_lock(), Err(LockError::Busy)));
        drop(guard);
        assert!(!other.is_busy().unwrap());
        assert!(other.try_lock().is_ok());
    }
}
