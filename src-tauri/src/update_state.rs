use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

#[derive(serde::Deserialize, serde::Serialize)]
pub struct PendingUpdate {
    pub previous_sha256: String,
    pub replacement_sha256: String,
    pub confirmed: bool,
}

#[derive(Debug)]
pub enum PendingUpdateReadError {
    Unavailable(String),
    Damaged(String),
}

impl From<PendingUpdateReadError> for String {
    fn from(error: PendingUpdateReadError) -> Self {
        match error {
            PendingUpdateReadError::Unavailable(message)
            | PendingUpdateReadError::Damaged(message) => message,
        }
    }
}

impl PendingUpdate {
    pub fn journal_path(target: &Path) -> Option<PathBuf> {
        let name = target.file_name()?.to_str()?;
        Some(target.with_file_name(format!("{name}.oaoi_update_pending.json")))
    }

    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        Self::load_checked(path).map_err(String::from)
    }

    pub fn load_checked(path: &Path) -> Result<Option<Self>, PendingUpdateReadError> {
        use PendingUpdateReadError::{Damaged, Unavailable};

        if !update_file_exists(path).map_err(Unavailable)? {
            return Ok(None);
        }
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(Unavailable(format!("读取待完成的更新事务失败: {error}")));
            }
        };
        let mut bytes = Vec::new();
        file.take(4097)
            .read_to_end(&mut bytes)
            .map_err(|error| Unavailable(format!("读取待完成的更新事务失败: {error}")))?;
        if bytes.len() > 4096 {
            return Err(Damaged("更新事务记录超出大小限制".to_string()));
        }
        let mut state: Self = serde_json::from_slice(&bytes)
            .map_err(|error| Damaged(format!("更新事务记录损坏，已保留现有备份: {error}")))?;
        state.previous_sha256 =
            crate::normalize_update_sha256(&state.previous_sha256).map_err(Damaged)?;
        state.replacement_sha256 =
            crate::normalize_update_sha256(&state.replacement_sha256).map_err(Damaged)?;
        Ok(Some(state))
    }

    #[cfg(windows)]
    pub fn needs_confirmation(target: &Path) -> Result<bool, String> {
        let Some(journal) = Self::journal_path(target) else {
            return Ok(false);
        };
        match Self::load(&journal)? {
            Some(state) if !state.confirmed => {
                Ok(crate::file_sha256(target)? == state.replacement_sha256)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct UpdateCommitMonitor {
    journal: PathBuf,
    replacement_sha256: String,
}

#[cfg(windows)]
impl UpdateCommitMonitor {
    pub(crate) fn for_target(target: &Path) -> Result<Option<Self>, String> {
        let Some(journal) = PendingUpdate::journal_path(target) else {
            return Ok(None);
        };
        let Some(state) = PendingUpdate::load(&journal)? else {
            return Ok(None);
        };
        if crate::file_sha256(target)? != state.replacement_sha256 {
            return Ok(None);
        }
        Ok(Some(Self {
            journal,
            replacement_sha256: state.replacement_sha256,
        }))
    }

    pub(crate) fn committed(&self) -> Result<bool, String> {
        // 已核对的事务记录消失或持久标记已确认时，更新才算提交。
        Ok(PendingUpdate::load(&self.journal)?.is_none_or(|state| {
            state.confirmed && state.replacement_sha256 == self.replacement_sha256
        }))
    }
}

pub fn update_file_exists(path: &Path) -> Result<bool, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("检查更新文件失败 {}: {error}", path.display())),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(format!(
                "更新文件不能是 Windows 重解析点: {}",
                path.display()
            ));
        }
    }
    if !metadata.is_file() {
        return Err(format!("更新路径不是普通文件: {}", path.display()));
    }
    Ok(true)
}
