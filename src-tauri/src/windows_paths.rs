//! 为原生 Windows 文件接口保留扩展路径，避免提交阶段重新受到 MAX_PATH 限制。

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

pub(crate) fn extended_path_wide(path: &Path) -> io::Result<Vec<u16>> {
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "文件路径包含空字符",
        ));
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "文件路径缺少文件名"))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // 目标可能尚未存在，仅规范化父目录并保留本地或 UNC 扩展前缀。
    let absolute = parent.canonicalize()?.join(name);
    Ok(absolute
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect())
}

pub(crate) fn move_path_to_vacant_name(source: &Path, target: &Path) -> io::Result<()> {
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(source: *const u16, target: *const u16, flags: u32) -> i32;
    }

    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let source = extended_path_wide(source)?;
    let target = extended_path_wide(target)?;
    // 仅移动到空闲名称，保留已存在的目标。
    let moved = unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    pub(crate) fn unc_alias(path: &std::path::Path) -> Option<PathBuf> {
        let absolute = path.to_string_lossy();
        let local = absolute.strip_prefix(r"\\?\").unwrap_or(&absolute);
        let (drive, rest) = local.split_once(':')?;
        let remote = PathBuf::from(format!(r"\\localhost\{drive}${rest}"));
        remote.is_dir().then_some(remote)
    }

    pub(crate) struct LongPathDirectory {
        root: PathBuf,
        pub(crate) path: PathBuf,
    }

    impl LongPathDirectory {
        pub(crate) fn new(label: &str) -> Self {
            Self::with_minimum_length(label, 280)
        }

        pub(crate) fn with_minimum_length(label: &str, minimum: usize) -> Self {
            let root = std::env::temp_dir().join(format!(
                "oaoi-winpath-{}-{}-{:016x}",
                label,
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir(&root).unwrap();
            let mut path = root.clone();
            assert!(!path.to_string_lossy().starts_with(r"\\?\"));
            while path.as_os_str().encode_wide().count() < minimum {
                path.push("中文长路径测试目录");
            }
            std::fs::create_dir_all(&path).unwrap();
            Self { root, path }
        }
    }

    impl Drop for LongPathDirectory {
        fn drop(&mut self) {
            let resolved = self.root.canonicalize().unwrap();
            // 递归清理前确认目标是本测试创建的独立系统临时目录。
            assert_eq!(
                resolved.parent(),
                Some(std::env::temp_dir().canonicalize().unwrap().as_path())
            );
            assert!(resolved
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-winpath-"));
            std::fs::remove_dir_all(resolved).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    fn decode(wide: &[u16]) -> PathBuf {
        assert_eq!(wide.last(), Some(&0));
        assert!(!wide[..wide.len() - 1].contains(&0));
        PathBuf::from(OsString::from_wide(&wide[..wide.len() - 1]))
    }

    #[test]
    fn 相对文件名保留中文且不要求目标已经存在() {
        let name = Path::new("尚未创建的中文目标.tmp");
        let actual = decode(&extended_path_wide(name).unwrap());
        assert_eq!(actual, Path::new(".").canonicalize().unwrap().join(name));
        assert!(actual.to_string_lossy().starts_with(r"\\?\"));
    }

    #[test]
    fn 普通长路径和已扩展路径解析到相同目标() {
        let directory = test_support::LongPathDirectory::new("encoding");
        let target = directory.path.join("新的中文文件.json");
        let expected = directory
            .path
            .canonicalize()
            .unwrap()
            .join(target.file_name().unwrap());
        assert_eq!(decode(&extended_path_wide(&target).unwrap()), expected);
        assert_eq!(decode(&extended_path_wide(&expected).unwrap()), expected);
        if let Some(share) = test_support::unc_alias(&directory.path) {
            let name = target.file_name().unwrap();
            let remote = decode(&extended_path_wide(&share.join(name)).unwrap());
            assert_eq!(remote, share.canonicalize().unwrap().join(name));
        }
        assert!(!target.exists());
    }

    #[test]
    fn 无效文件名空字符及缺少父目录会明确失败() {
        for path in ["", ".", r"C:\", "bad\0name/file", "bad\0name"] {
            assert_eq!(
                extended_path_wide(Path::new(path)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let directory = test_support::LongPathDirectory::new("missing-parent");
        assert_eq!(
            extended_path_wide(&directory.path.join("不存在目录/file.json"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }
}
