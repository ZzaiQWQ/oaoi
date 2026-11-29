
use sha2::{Digest, Sha256, Sha512};
use std::fs::{self as stdfs, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub fn prepare_parent(dest: &Path) -> Result<(), String> {
    // 创建目录前先检查已有父级，避免 Windows 重解析点把目录创建到管理范围外。
    ensure_managed_path_safe(dest)?;
    if let Some(parent) = dest.parent() {
        ensure_managed_path_safe(parent)?;
        stdfs::create_dir_all(parent).map_err(|e| format!("create parent failed: {}", e))?;
    }
    ensure_managed_path_safe(dest)?;
    Ok(())
}

pub fn ensure_part_file(part: &Path, total: u64) -> Result<(), String> {
    ensure_managed_path_safe(part)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(part)
        .map_err(|e| format!("open part file failed: {}", e))?;
    let current_len = file
        .metadata()
        .map_err(|e| format!("read part metadata failed: {}", e))?
        .len();
    if current_len != total {
        file.set_len(total)
            .map_err(|e| format!("preallocate part file failed: {}", e))?;
    }
    Ok(())
}

/// Windows 读取期间拒绝写入和替换，使摘要与后续使用的内容属于同一个文件。
pub(crate) fn open_stable_read(path: &Path) -> Result<File, String> {
    ensure_managed_path_safe(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1).custom_flags(0x0020_0000);
    }
    let file = options.open(path).map_err(|error| format!("打开缓存文件 {} 失败: {error}", path.display()))?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || is_windows_reparse_point(&metadata) {
        return Err(format!("缓存路径不是普通文件: {}", path.display()));
    }
    Ok(file)
}

pub(crate) fn stable_sha1_matches(
    path: &Path, size: Option<u64>, expected: &str, cancel: Option<&AtomicBool>,
) -> Result<bool, String> {
    check_cancelled(cancel)?;
    let Ok(mut file) = open_stable_read(path) else { return Ok(false) };
    if size.is_some_and(|expected| file.metadata().map_or(true, |meta| meta.len() != expected)) {
        return Ok(false);
    }
    Ok(hash_reader_sha1(&mut file, cancel)?.eq_ignore_ascii_case(expected))
}

pub fn partial_path(dest: &Path) -> PathBuf {
    with_suffix(dest, ".oaoi.part")
}

pub fn resume_path(dest: &Path) -> PathBuf {
    with_suffix(dest, ".oaoi.dl")
}

pub fn streaming_fallback_path(dest: &Path) -> PathBuf {
    with_suffix(dest, ".oaoi.stream")
}

pub fn resume_temp_path(dest: &Path) -> PathBuf {
    resume_path(dest).with_extension("oaoi.dl.tmp")
}

pub fn managed_paths(dest: &Path) -> Vec<PathBuf> {
    vec![
        dest.to_path_buf(),
        partial_path(dest),
        resume_path(dest),
        streaming_fallback_path(dest),
        resume_temp_path(dest),
        replacement_backup_path(dest),
    ]
}

#[cfg(windows)]
fn is_windows_reparse_point(metadata: &stdfs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_metadata: &stdfs::Metadata) -> bool {
    false
}

/// 检查下载目标及其已有父级，避免 sidecar 跟随符号链接或 Windows 重解析点写出目录。
pub(crate) fn ensure_managed_path_safe(path: &Path) -> Result<(), String> {
    let mut current = path.to_path_buf();
    loop {
        match stdfs::symlink_metadata(&current) {
            Ok(metadata)
                if metadata.file_type().is_symlink() || is_windows_reparse_point(&metadata) =>
            {
                return Err(format!(
                    "下载路径包含符号链接或 Windows 重解析点: {}",
                    current.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("检查下载路径失败 {}: {}", current.display(), error)),
        }
        if !current.pop() {
            break;
        }
    }
    Ok(())
}

fn with_suffix(dest: &Path, suffix: &str) -> PathBuf {
    let mut out = dest.to_path_buf();
    let name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    out.set_file_name(format!("{name}{suffix}"));
    out
}

pub fn finalize_part_file(
    part: &Path,
    dest: &Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
) -> Result<(), String> {
    finalize_part_file_inner(part, dest, expected_size, expected_sha1, None, None)
}

/// 缺少发行方摘要时逐条读取和校验 CRC，文件长度相等也不能证明 JAR 完整。
pub(crate) fn verify_jar_integrity(path: &Path, cancel: Option<&AtomicBool>) -> Result<(), String> {
    check_cancelled(cancel)?;
    let mut file = open_stable_read(path)
        .map_err(|error| format!("jar check failed: {}: {error}", path.display()))?;
    verify_jar_reader_integrity(&mut file, path, cancel)
}

pub(crate) fn verify_jar_reader_integrity(
    file: &mut File,
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    const MAX_JAR_SIZE: u64 = 1024 * 1024 * 1024;
    const MAX_JAR_ENTRIES: usize = 65_536;
    let invalid = |reason: &str| format!("jar check failed: {}: {reason}", path.display());
    check_cancelled(cancel)?;
    let metadata = file
        .metadata()
        .map_err(|error| invalid(&error.to_string()))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_JAR_SIZE {
        return Err(invalid("文件类型或大小无效"));
    }
    file.seek(SeekFrom::Start(0)).map_err(|error| invalid(&error.to_string()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| invalid(&error.to_string()))?;
    if archive.len() > MAX_JAR_ENTRIES {
        return Err(invalid("归档条目数量超出限制"));
    }
    let mut expanded = 0u64;
    let mut has_file = false;
    let mut buffer = [0u8; 64 * 1024];
    for index in 0..archive.len() {
        check_cancelled(cancel)?;
        let entry = archive
            .by_index(index)
            .map_err(|error| invalid(&error.to_string()))?;
        has_file |= entry.is_file();
        let size = entry.size();
        expanded = expanded
            .checked_add(size)
            .filter(|size| *size <= MAX_JAR_SIZE)
            .ok_or_else(|| invalid("归档解压大小超出限制"))?;
        // 对每条记录多读一个字节，以便到达 EOF 时核对 CRC。
        let mut entry = entry.take(size + 1);
        let mut read = 0;
        loop {
            check_cancelled(cancel)?;
            let count = entry
                .read(&mut buffer)
                .map_err(|error| invalid(&error.to_string()))?;
            if count == 0 {
                break;
            }
            read += count as u64;
        }
        if read != size {
            return Err(invalid("归档条目实际大小不匹配"));
        }
    }
    if !has_file {
        return Err(invalid("归档中没有文件"));
    }
    Ok(())
}

pub fn finalize_part_file_with_cancel(
    part: &Path,
    dest: &Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
    expected_sha512: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    finalize_part_file_inner(
        part,
        dest,
        expected_size,
        expected_sha1,
        expected_sha512,
        Some(cancel),
    )
}

fn finalize_part_file_inner(
    part: &Path,
    dest: &Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
    expected_sha512: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    check_cancelled(cancel)?;
    ensure_managed_path_safe(part)?;
    ensure_managed_path_safe(dest)?;
    if dest.is_dir() {
        return Err(format!(
            "destination path is a directory: {}",
            dest.display()
        ));
    }
    if let Some(expected_size) = expected_size {
        check_cancelled(cancel)?;
        let actual_size = stdfs::metadata(part)
            .map_err(|e| format!("read part metadata failed: {}", e))?
            .len();
        check_cancelled(cancel)?;
        if actual_size != expected_size {
            let _ = stdfs::remove_file(part);
            return Err(format!(
                "size check failed: expected {expected_size}, got {actual_size}"
            ));
        }
    }

    if let Some(error) = digest_mismatch(part, expected_sha1, expected_sha512, cancel)? {
        let _ = stdfs::remove_file(part);
        return Err(error);
    }

    sync_file_data(part)?;
    check_cancelled(cancel)?;
    replace_part_file_inner(part, dest, cancel, replace_file_atomically)
}

pub fn existing_file_ok(
    dest: &Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
) -> bool {
    existing_file_ok_inner(dest, expected_size, expected_sha1, None, None).unwrap_or(false)
}

pub fn existing_file_ok_with_cancel(
    dest: &Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
    expected_sha512: Option<&str>,
    cancel: &AtomicBool,
) -> Result<bool, String> {
    existing_file_ok_inner(
        dest,
        expected_size,
        expected_sha1,
        expected_sha512,
        Some(cancel),
    )
}

fn existing_file_ok_inner(
    dest: &Path,
    expected_size: Option<u64>,
    expected_sha1: Option<&str>,
    expected_sha512: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, String> {
    check_cancelled(cancel)?;
    ensure_managed_path_safe(dest)?;
    if !dest.is_file() {
        return Ok(false);
    }
    if let Some(expected_size) = expected_size {
        let actual_size = stdfs::metadata(dest).map(|m| m.len()).ok();
        check_cancelled(cancel)?;
        if actual_size != Some(expected_size) {
            return Ok(false);
        }
    }
    if expected_sha1.is_none() && expected_sha512.is_none() {
        return Ok(expected_size.is_some());
    }
    match digest_mismatch(dest, expected_sha1, expected_sha512, cancel) {
        Ok(result) => Ok(result.is_none()),
        Err(error) if error == "cancelled" => Err(error),
        Err(_) => Ok(false),
    }
}

fn replace_part_file(part: &Path, dest: &Path) -> Result<(), String> {
    replace_part_file_inner(part, dest, None, replace_file_atomically)
}

fn replace_part_file_inner(
    part: &Path,
    dest: &Path,
    cancel: Option<&AtomicBool>,
    replace: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<(), String> {
    check_cancelled(cancel)?;
    ensure_managed_path_safe(part)?;
    ensure_managed_path_safe(dest)?;
    let backup_pending = check_replacement_state(dest)?;
    if dest.is_dir() {
        return Err(format!(
            "destination path is a directory: {}",
            dest.display()
        ));
    }
    let backup_path = replacement_backup_path(dest);
    if backup_pending {
        // 固定备份属于上次替换。通过最后一次取消检查后，提交新文件不得再回退到该备份。
        check_cancelled(cancel)?;
        replace(part, dest).map_err(|error| format!("move part file failed: {error}"))?;
        cleanup_committed_backup(&backup_path);
        return Ok(());
    }
    let backup = if dest.exists() {
        let backup = backup_path;
        stdfs::rename(dest, &backup).map_err(|e| format!("backup old file failed: {}", e))?;
        Some(backup)
    } else {
        None
    };

    if let Err(error) = check_cancelled(cancel) {
        restore_backup_after_cancel(backup.as_deref(), dest)?;
        return Err(error);
    }

    match replace(part, dest) {
        Ok(()) => {
            if let Err(error) = check_cancelled(cancel) {
                restore_new_part_after_cancel(part, dest, backup.as_deref())?;
                return Err(error);
            }
            if let Some(backup) = backup {
                cleanup_committed_backup(&backup);
            }
            Ok(())
        }
        Err(error) => Err(recover_replaced_file(error, backup.as_deref(), dest)),
    }
}

/// 恢复上次在目标替换临界区中断后留下的固定备份。
pub fn recover_interrupted_replace(dest: &Path) -> Result<(), String> {
    let pending = check_replacement_state(dest)?;
    if pending && !dest.exists() {
        let backup = replacement_backup_path(dest);
        stdfs::rename(&backup, dest).map_err(|error| {
            format!(
                "restore interrupted replacement failed: {error}; backup retained at {}",
                backup.display()
            )
        })?;
    }
    Ok(())
}

pub(crate) fn check_replacement_state(dest: &Path) -> Result<bool, String> {
    let backup = replacement_backup_path(dest);
    ensure_managed_path_safe(dest)?;
    ensure_managed_path_safe(&backup)?;
    if !backup.exists() {
        return Ok(false);
    }
    if backup.is_dir() {
        return Err(format!(
            "replacement backup is a directory; backup retained at {}",
            backup.display()
        ));
    }
    if dest.is_dir() {
        return Err(format!(
            "destination path is a directory; replacement backup retained at {}",
            backup.display()
        ));
    }

    // 下载任务将备份保留到通过摘要校验或新文件完整提交。
    Ok(true)
}

pub fn confirm_verified_replacement(dest: &Path) {
    let backup = replacement_backup_path(dest);
    if backup.exists() && sync_file_data(dest).is_ok() {
        cleanup_committed_backup(&backup);
    }
}

#[cfg(windows)]
pub(crate) fn replace_file_atomically(source: &Path, dest: &Path) -> io::Result<()> {
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(source: *const u16, dest: *const u16, flags: u32) -> i32;
    }
    const REPLACE_EXISTING: u32 = 0x1;
    const WRITE_THROUGH: u32 = 0x8;
    let source = crate::windows_paths::extended_path_wide(source)?;
    let dest = crate::windows_paths::extended_path_wide(dest)?;
    // 两个缓冲区在调用结束前保持有效，且末尾已补 UTF-16 空字符。
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            dest.as_ptr(),
            REPLACE_EXISTING | WRITE_THROUGH,
        )
    };
    if moved == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn replace_file_atomically(source: &Path, dest: &Path) -> io::Result<()> {
    stdfs::rename(source, dest)
}

fn cleanup_committed_backup(backup: &Path) {
    if let Err(error) = stdfs::remove_file(backup) {
        if error.kind() != io::ErrorKind::NotFound {
            eprintln!(
                "[download] 暂无法清理已提交的文件备份 {}: {}",
                backup.display(),
                error
            );
        }
    }
}

fn restore_backup_after_cancel(backup: Option<&Path>, dest: &Path) -> Result<(), String> {
    let Some(backup) = backup else {
        return Ok(());
    };
    ensure_managed_path_safe(backup)?;
    ensure_managed_path_safe(dest)?;
    stdfs::rename(backup, dest).map_err(|e| {
        format!(
            "cancelled; restore old file failed: {}; backup retained at {}",
            e,
            backup.display()
        )
    })
}

fn restore_new_part_after_cancel(
    part: &Path,
    dest: &Path,
    backup: Option<&Path>,
) -> Result<(), String> {
    ensure_managed_path_safe(part)?;
    ensure_managed_path_safe(dest)?;
    stdfs::rename(dest, part).map_err(|e| format!("cancelled; restore part file failed: {}", e))?;
    restore_backup_after_cancel(backup, dest)
}

pub fn sync_file_data(path: &Path) -> Result<(), String> {
    ensure_managed_path_safe(path)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("open part file for sync failed: {}", e))?
        .sync_data()
        .map_err(|e| format!("sync part file failed: {}", e))
}

fn recover_replaced_file(replace_error: io::Error, backup: Option<&Path>, dest: &Path) -> String {
    let Some(backup) = backup else {
        return format!("move part file failed: {}", replace_error);
    };
    match stdfs::rename(backup, dest) {
        Ok(()) => format!(
            "move part file failed: {}; old file restored",
            replace_error
        ),
        Err(restore_error) => format!(
            "move part file failed: {}; restore old file failed: {}; backup retained at {}",
            replace_error,
            restore_error,
            backup.display()
        ),
    }
}

pub(crate) fn replacement_backup_path(dest: &Path) -> PathBuf {
    with_suffix(dest, ".oaoi.replace.bak")
}

pub fn hash_file_sha1(path: &Path) -> Result<String, String> {
    hash_file_sha1_inner(path, None)
}

pub(crate) fn hash_file_sha1_with_cancel(path: &Path, cancel: &AtomicBool) -> Result<String, String> {
    hash_file_sha1_inner(path, Some(cancel))
}

pub(crate) fn hash_reader_sha256(
    reader: &mut impl Read,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    let mut digest = Sha256::new();
    read_digest_input(reader, cancel, |chunk| digest.update(chunk))?;
    Ok(format!("{:x}", digest.finalize()))
}

fn hash_file_sha1_inner(path: &Path, cancel: Option<&AtomicBool>) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("open for sha1 failed: {}", e))?;
    hash_reader_sha1(&mut file, cancel)
}

pub(crate) fn hash_reader_sha1(reader: &mut impl Read, cancel: Option<&AtomicBool>) -> Result<String, String> {
    let mut sha1 = sha1_smol::Sha1::new();
    read_digest_input(reader, cancel, |chunk| sha1.update(chunk))?;
    Ok(sha1.digest().to_string())
}

fn digest_mismatch(
    path: &Path,
    sha1: Option<&str>,
    sha512: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<String>, String> {
    if sha1.is_none() && sha512.is_none() {
        return Ok(None);
    }
    let mut file = File::open(path).map_err(|error| format!("open for digest failed: {error}"))?;
    digest_mismatch_reader(&mut file, sha1, sha512, cancel)
}

pub(crate) fn digest_mismatch_reader(
    reader: &mut impl Read,
    sha1: Option<&str>,
    sha512: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<String>, String> {
    if sha1.is_none() && sha512.is_none() {
        return Ok(None);
    }
    let mut sha1_hasher = sha1.map(|_| sha1_smol::Sha1::new());
    let mut sha512_hasher = sha512.map(|_| Sha512::new());
    // 清单可以声明两种摘要。读取同一份字节并分别校验，避免重复磁盘 I/O。
    read_digest_input(reader, cancel, |chunk| {
        if let Some(hasher) = &mut sha1_hasher {
            hasher.update(chunk);
        }
        if let Some(hasher) = &mut sha512_hasher {
            hasher.update(chunk);
        }
    })?;
    if let Some((expected, hasher)) = sha1.zip(sha1_hasher) {
        let actual = hasher.digest().to_string();
        if !actual.eq_ignore_ascii_case(expected) {
            return Ok(Some(format!(
                "sha1 check failed: expected {expected}, got {actual}"
            )));
        }
    }
    if let Some((expected, hasher)) = sha512.zip(sha512_hasher) {
        let actual = format!("{:x}", hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            return Ok(Some(format!(
                "sha512 check failed: expected {expected}, got {actual}"
            )));
        }
    }
    Ok(None)
}

fn read_digest_input(
    reader: &mut impl Read,
    cancel: Option<&AtomicBool>,
    mut update: impl FnMut(&[u8]),
) -> Result<(), String> {
    let mut buffer = vec![0_u8; 128 * 1024];
    loop {
        check_cancelled(cancel)?;
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("read for digest failed: {error}"))?;
        if read == 0 {
            return check_cancelled(cancel);
        }
        check_cancelled(cancel)?;
        update(&buffer[..read]);
    }
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        Err("cancelled".to_string())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub fn write_all_at(file: &File, mut buffer: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buffer.is_empty() {
        let written = file.seek_write(buffer, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        offset += written as u64;
        buffer = &buffer[written..];
    }
    Ok(())
}

#[cfg(unix)]
pub fn write_all_at(file: &File, buffer: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buffer, offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct CancellingReader<'a> {
        bytes: &'a [u8],
        cancel: &'a AtomicBool,
        read: bool,
    }

    impl Read for CancellingReader<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.read {
                return Ok(0);
            }
            let count = self.bytes.len().min(buffer.len());
            buffer[..count].copy_from_slice(&self.bytes[..count]);
            self.read = true;
            self.cancel.store(true, Ordering::Relaxed);
            Ok(count)
        }
    }

    #[test]
    fn finalize_removes_part_on_size_mismatch() {
        let dir = std::env::temp_dir().join(format!(
            "oaoi-finalize-size-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_millis())
                .unwrap_or(0)
        ));
        stdfs::create_dir_all(&dir).unwrap();
        let part = dir.join("file.bin.oaoi.part");
        let dest = dir.join("file.bin");
        stdfs::write(&part, b"bad").unwrap();

        let error = finalize_part_file(&part, &dest, Some(10), None).unwrap_err();

        assert!(error.contains("size check failed"));
        assert!(!part.exists());
        let _ = stdfs::remove_dir_all(dir);
    }

    #[test]
    fn replace_failure_restores_existing_destination() {
        let dir = unique_test_dir("replace-restore");
        stdfs::create_dir_all(&dir).unwrap();
        let part = dir.join("missing.part");
        let dest = dir.join("file.bin");
        stdfs::write(&dest, b"old").unwrap();

        let error = replace_part_file(&part, &dest).unwrap_err();

        assert!(error.contains("old file restored"));
        assert_eq!(stdfs::read(&dest).unwrap(), b"old");
        assert!(!dir_has_replacement_backup(&dir));
        let _ = stdfs::remove_dir_all(dir);
    }

    #[test]
    fn failed_restore_keeps_backup_and_reports_path() {
        let dir = unique_test_dir("replace-backup");
        stdfs::create_dir_all(&dir).unwrap();
        let backup = dir.join("file.bin.backup");
        let dest = dir.join("file.bin");
        stdfs::write(&backup, b"old").unwrap();
        stdfs::create_dir_all(&dest).unwrap();
        stdfs::write(dest.join("occupied"), b"x").unwrap();

        let error = recover_replaced_file(
            io::Error::new(io::ErrorKind::Other, "replace failed"),
            Some(&backup),
            &dest,
        );

        assert!(error.contains("restore old file failed"));
        assert!(error.contains(&backup.display().to_string()));
        assert_eq!(stdfs::read(&backup).unwrap(), b"old");
        let _ = stdfs::remove_dir_all(dir);
    }

    #[test]
    fn finalize_rejects_existing_destination_directory() {
        let dir = unique_test_dir("directory-destination");
        stdfs::create_dir_all(&dir).unwrap();
        let part = dir.join("file.bin.oaoi.part");
        let dest = dir.join("file.bin");
        stdfs::write(&part, b"new").unwrap();
        stdfs::create_dir_all(&dest).unwrap();

        let error = finalize_part_file(&part, &dest, Some(3), None).unwrap_err();

        assert!(error.contains("destination path is a directory"));
        assert!(dest.is_dir());
        assert_eq!(stdfs::read(&part).unwrap(), b"new");
        let _ = stdfs::remove_dir_all(dir);
    }

    #[test]
    fn sha1_stops_when_cancelled_during_read() {
        let cancel = AtomicBool::new(false);
        let mut reader = CancellingReader {
            bytes: b"cancel hash",
            cancel: &cancel,
            read: false,
        };

        let error = hash_reader_sha1(&mut reader, Some(&cancel)).unwrap_err();

        assert_eq!(error, "cancelled");
    }

    #[test]
    fn finalize_keeps_part_when_already_cancelled() {
        let dir = unique_test_dir("finalize-cancelled");
        stdfs::create_dir_all(&dir).unwrap();
        let part = dir.join("file.bin.oaoi.part");
        let dest = dir.join("file.bin");
        stdfs::write(&part, b"new").unwrap();
        let cancel = AtomicBool::new(true);

        let error =
            finalize_part_file_with_cancel(&part, &dest, Some(3), None, None, &cancel).unwrap_err();

        assert_eq!(error, "cancelled");
        assert_eq!(stdfs::read(&part).unwrap(), b"new");
        assert!(!dest.exists());
        let _ = stdfs::remove_dir_all(dir);
    }

    #[test]
    fn cancelled_replacement_restores_old_destination() {
        let dir = unique_test_dir("replace-cancelled");
        stdfs::create_dir_all(&dir).unwrap();
        let part = dir.join("file.bin.oaoi.part");
        let dest = dir.join("file.bin");
        let backup = dir.join("file.bin.backup");
        stdfs::write(&dest, b"new").unwrap();
        stdfs::write(&backup, b"old").unwrap();

        restore_new_part_after_cancel(&part, &dest, Some(&backup)).unwrap();

        assert_eq!(stdfs::read(&part).unwrap(), b"new");
        assert_eq!(stdfs::read(&dest).unwrap(), b"old");
        assert!(!backup.exists());
        let _ = stdfs::remove_dir_all(dir);
    }

    #[test]
    fn 待确认备份存在时提交前的取消保留旧文件且迟到的取消不移除新文件() {
        let dir = unique_test_dir("pending-replacement-cancelled");
        stdfs::create_dir_all(&dir).unwrap();
        let dest = dir.join("file.bin");
        let backup = replacement_backup_path(&dest);
        let part = partial_path(&dest);
        stdfs::write(&backup, b"old").unwrap();
        stdfs::write(&dest, b"current").unwrap();
        stdfs::write(&part, b"new").unwrap();
        let cancel = AtomicBool::new(true);

        assert_eq!(
            replace_part_file_inner(&part, &dest, Some(&cancel), replace_file_atomically)
                .unwrap_err(),
            "cancelled"
        );
        assert_eq!(stdfs::read(&dest).unwrap(), b"current");
        assert_eq!(stdfs::read(&backup).unwrap(), b"old");
        assert_eq!(stdfs::read(&part).unwrap(), b"new");

        cancel.store(false, Ordering::Relaxed);
        replace_part_file_inner(&part, &dest, Some(&cancel), |source, target| {
            replace_file_atomically(source, target)?;
            cancel.store(true, Ordering::Relaxed);
            Ok(())
        })
        .unwrap();
        assert_eq!(stdfs::read(&dest).unwrap(), b"new");
        assert!(!backup.exists());
        assert!(!part.exists());
        stdfs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_replace_before_install_restores_old_destination() {
        let dir = unique_test_dir("replace-recover-old");
        stdfs::create_dir_all(&dir).unwrap();
        let dest = dir.join("file.bin");
        let backup = replacement_backup_path(&dest);
        stdfs::write(&backup, b"old").unwrap();

        recover_interrupted_replace(&dest).unwrap();

        assert_eq!(stdfs::read(&dest).unwrap(), b"old");
        assert!(!backup.exists());
        let _ = stdfs::remove_dir_all(dir);
    }

    #[test]
    fn interrupted_replace_keeps_backup_until_new_destination_is_verified() {
        let dir = unique_test_dir("replace-finish-commit");
        stdfs::create_dir_all(&dir).unwrap();
        let dest = dir.join("file.bin");
        let backup = replacement_backup_path(&dest);
        stdfs::write(&dest, b"new").unwrap();
        stdfs::write(&backup, b"old").unwrap();

        recover_interrupted_replace(&dest).unwrap();

        assert_eq!(stdfs::read(&dest).unwrap(), b"new");
        assert_eq!(stdfs::read(&backup).unwrap(), b"old");
        let hash = hash_file_sha1(&dest).unwrap();
        assert!(existing_file_ok(&dest, Some(3), Some(&hash)));
        confirm_verified_replacement(&dest);
        assert!(!backup.exists());
        let _ = stdfs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn 已占用的旧备份不妨碍复用完整的新文件() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = unique_test_dir("locked-replacement-backup");
        stdfs::create_dir_all(&dir).unwrap();
        let dest = dir.join("file.bin");
        let backup = replacement_backup_path(&dest);
        stdfs::write(&dest, b"new").unwrap();
        stdfs::write(&backup, b"old").unwrap();
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&backup)
            .unwrap();

        let hash = hash_file_sha1(&dest).unwrap();
        recover_interrupted_replace(&dest).unwrap();
        assert!(existing_file_ok(&dest, Some(3), Some(&hash)));
        confirm_verified_replacement(&dest);
        assert!(backup.exists());
        drop(locked);
        confirm_verified_replacement(&dest);
        assert!(!backup.exists());
        let _ = stdfs::remove_dir_all(dir);
    }

    #[test]
    fn 单独声明_sha512_也会校验同尺寸缓存和提交文件() {
        let dir = unique_test_dir("sha512-check");
        stdfs::create_dir(&dir).unwrap();
        let dest = dir.join("file.jar");
        let part = partial_path(&dest);
        let cancel = AtomicBool::new(false);
        let data = b"right";
        let sha512 = format!("{:x}", Sha512::digest(data));
        stdfs::write(&dest, b"wrong").unwrap();
        assert!(
            !existing_file_ok_with_cancel(&dest, Some(5), None, Some(&sha512), &cancel).unwrap()
        );

        stdfs::write(&part, b"wrong").unwrap();
        assert!(finalize_part_file_with_cancel(
            &part,
            &dest,
            Some(5),
            None,
            Some(&sha512),
            &cancel
        )
        .unwrap_err()
        .contains("sha512"));
        assert_eq!(stdfs::read(&dest).unwrap(), b"wrong");
        stdfs::write(&part, data).unwrap();
        finalize_part_file_with_cancel(&part, &dest, Some(5), None, Some(&sha512), &cancel)
            .unwrap();
        assert!(
            existing_file_ok_with_cancel(&dest, Some(5), None, Some(&sha512), &cancel).unwrap()
        );
        stdfs::remove_file(dest).unwrap();
        stdfs::remove_dir(dir).unwrap();
    }

    #[test]
    fn 无校验信息的残留文件不会被视为完整下载() {
        let dir = unique_test_dir("existing-without-metadata");
        stdfs::create_dir_all(&dir).unwrap();
        let dest = dir.join("file.bin");
        stdfs::write(&dest, b"partial").unwrap();
        assert!(!existing_file_ok(&dest, None, None));
        assert!(existing_file_ok(&dest, Some(7), None));
        assert!(!existing_file_ok(
            &dest,
            Some(7),
            Some("0000000000000000000000000000000000000000")
        ));
        let _ = stdfs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn sidecar符号链接不会被预分配写入() {
        let dir = unique_test_dir("sidecar-link");
        stdfs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside.bin");
        let part = dir.join("file.bin.oaoi.part");
        stdfs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, &part).unwrap();
        assert!(ensure_part_file(&part, 32).is_err());
        assert_eq!(stdfs::read(&outside).unwrap(), b"outside");
        let _ = stdfs::remove_file(&part);
        let _ = stdfs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows目录联接不能创建下载父级或修改外部文件() {
        use std::os::windows::process::CommandExt;
        let dir = unique_test_dir("junction-parent");
        let outside = dir.join("outside");
        let link = dir.join("link");
        stdfs::create_dir_all(&outside).unwrap();
        let marker = outside.join("marker.bin");
        stdfs::write(&marker, b"outside").unwrap();
        let output = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "创建测试目录联接失败: {:?}",
            output
        );
        assert!(prepare_parent(&link.join("new").join("file.bin")).is_err());
        assert!(!outside.join("new").exists());
        assert!(ensure_part_file(&link.join("marker.bin"), 64).is_err());
        assert_eq!(stdfs::read(&marker).unwrap(), b"outside");
        assert!(crate::instance::safe_join(&dir, "link/marker.bin").is_err());
        stdfs::remove_dir(&link).unwrap();
        stdfs::remove_dir_all(&dir).unwrap();
    }

    fn unique_test_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "oaoi-{label}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ))
    }

    fn dir_has_replacement_backup(dir: &Path) -> bool {
        stdfs::read_dir(dir)
            .map(|items| {
                items.filter_map(Result::ok).any(|item| {
                    item.file_name()
                        .to_string_lossy()
                        .contains(".oaoi.replace.")
                })
            })
            .unwrap_or(false)
    }
}
