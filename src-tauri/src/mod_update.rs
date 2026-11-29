use crate::downloader::event::{DownloadEvent, DownloadOutcome};
use crate::downloader::fs::ensure_managed_path_safe;
use crate::downloader::manager::{destination_key, same_destination as same_mod_path};
use crate::downloader::{
    DownloadCandidate, DownloadEngineOptions, DownloadManager, DownloadRequest,
};
use crate::instance::{resolve_game_dir, safe_path_name, version_dir};
use crate::mod_download::OnlineModVersionInfo;
use crate::modpack::MAX_MODPACK_ENTRY_SIZE;
use crate::modpack_sources::CurseForgeFileSource;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::Emitter;

const CACHE_DIR: &str = "launcher-data";
const UPDATE_CACHE_SUBDIR: &str = "mod-update-cache";
const UPDATE_ROLLBACK_SUBDIR: &str = "mod-update-rollback";
const CURSEFORGE_SOURCES_SUBDIR: &str = "curseforge-file-sources";
pub(crate) const LEGACY_INSTANCE_DELETE_STATE_FILE: &str = ".oaoi-delete-mod-update-state.json";
const LEGACY_INSTANCE_DELETE_STATE_FORMAT: &str = "oaoi-instance-delete-v1";
const INSTANCE_DELETE_STATE_SUBDIR: &str = "instance-delete-mod-state";
const INSTANCE_DELETE_STATE_FORMAT: &str = "oaoi-instance-delete-v2";
const RETIRED_INSTANCES_SUBDIR: &str = "deleted-instances";
const ISOLATED_INSTANCES_SUBDIR: &str = "damaged-instances";
const ISOLATED_MOD_STATE: &str = ".oaoi-mod-rollback.json";
// 旧计划重新核验文件归属和格式，回档记录仍可用。
pub(crate) const UPDATE_CACHE_VERSION: u32 = 17;
const FIRST_VERIFIED_MR_CACHE_VERSION: u32 = 16;
const FIRST_UNAMBIGUOUS_CF_CACHE_VERSION: u32 = 14;
const UPDATE_CACHE_TTL: Duration = Duration::from_secs(8 * 60 * 60);
const UPDATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const UPDATE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const MOD_API_SHORT_TIMEOUT: Duration = Duration::from_secs(10);
const MOD_API_LONG_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MOD_API_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const UPDATE_HASH_CONCURRENCY: usize = 64;
const MOD_UPDATE_DOWNLOAD_WORKERS: usize = 64;
const CURSEFORGE_MIRROR_HOST: &str = "mod.mcimirror.top";
const CURSEFORGE_MIRROR_DNS_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const CURSEFORGE_MIRROR_DNS_FAILURE_CACHE_TTL: Duration = Duration::from_secs(15);
const OLD_MOD_SUFFIX: &str = ".oaoi-old";
static MOD_UPDATE_STORE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static MOD_UPDATE_PLAN_GENERATION_COUNTER: AtomicU64 = AtomicU64::new(0);

fn mod_update_state_lock(path: &Path) -> Result<Arc<Mutex<()>>, String> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();
    // 同一实例的状态文件串行提交，解析路径和磁盘操作不占注册表锁。
    let key = crate::instance::normalized_path_task_key(path);
    let mut locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().map_err(|_| "Mod 更新存储锁已损坏".to_string())?;
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    Ok(lock)
}

fn mod_update_store_lock(game_root: &Path, safe_name: &str) -> Result<Arc<Mutex<()>>, String> {
    mod_update_state_lock(&staged_instance_mod_state_path(game_root, safe_name))
}

fn checked_mod_update_lock(
    game_dir: &str,
    name: &str,
) -> Result<Arc<crate::transaction_lock::TransactionLock>, String> {
    let safe_name = safe_path_name(name, "版本名")?;
    let mods_dir = version_dir(&resolve_game_dir(game_dir), &safe_name).join("mods");
    // 先拦截越界实例，再创建跨进程锁。持锁后仍按各入口校验实际事务路径。
    ensure_managed_path_safe(&mods_dir)?;
    crate::mod_manager::mod_mutation_lock(game_dir, &safe_name)
}

fn ensure_mod_update_paths_safe(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
) -> Result<(), String> {
    ensure_mod_rollback_paths_safe(game_root, safe_name, mods_dir)?;
    ensure_managed_path_safe(&update_cache_path(game_root, safe_name))
}

fn ensure_mod_rollback_paths_safe(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
) -> Result<(), String> {
    for path in [
        mods_dir.to_path_buf(),
        mod_update_rollback_path(game_root, safe_name),
        staged_instance_mod_state_path(game_root, safe_name),
        legacy_staged_instance_mod_state_path(game_root, safe_name),
    ] {
        ensure_managed_path_safe(&path)?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ModUpdateInfo {
    pub file_name: String,
    pub display_name: String,
    pub enabled: bool,
    pub source: String,
    pub project_id: String,
    pub current_id: String,
    pub latest_version_id: String,
    pub latest_version_name: String,
    pub latest_file_name: String,
    pub mc_versions: String,
    pub loaders: String,
    pub date: String,
    pub file_size: u64,
    #[serde(default)]
    pub mr_url: String,
    #[serde(default)]
    pub cf_url: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ModSourceLinkInfo {
    pub file_name: String,
    pub mr_url: String,
    pub cf_url: String,
    #[serde(default)]
    pub modrinth_checked: bool,
    #[serde(default)]
    pub curseforge_checked: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ModUpdateCacheView {
    pub name: String,
    pub mc_version: String,
    pub loader: String,
    pub updates: Vec<ModUpdateInfo>,
    pub links: Vec<ModSourceLinkInfo>,
    pub checked_at: Option<u64>,
    pub plan_generation: Option<String>,
    pub stale: bool,
    pub refreshing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_warning: Option<String>,
    pub message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModUpdateArtifactSelection {
    file_name: String,
    source: String,
    project_id: String,
    latest_version_id: String,
    latest_file_name: String,
}

impl ModUpdateArtifactSelection {
    fn matches_update(&self, update: &ModUpdateInfo) -> bool {
        self.source == update.source
            && self.project_id == update.project_id
            && self.latest_version_id == update.latest_version_id
            && self.latest_file_name == update.latest_file_name
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ModUpdateCacheEvent {
    game_dir: String,
    game_dir_identity: String,
    instance_identity: String,
    name: String,
    mc_version: String,
    loader: String,
    status: String,
    view: Option<ModUpdateCacheView>,
    message: String,
}

#[derive(Clone, Default)]
struct DetectedSources {
    modrinth: Option<ModrinthSource>,
    curseforge: Option<CurseForgeSource>,
    installed_project: Option<InstalledModProject>,
    modrinth_miss: SourceLookupMiss,
    curseforge_miss: SourceLookupMiss,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum SourceLookupMiss {
    #[default]
    Unconfirmed,
    NotFound,
    Ambiguous,
}

impl SourceLookupMiss {
    fn is_unconfirmed(&self) -> bool {
        *self == Self::Unconfirmed
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct InstalledModProject {
    source: String,
    project_id: String,
}

#[derive(Clone)]
struct ModrinthSource {
    project_id: String,
    version_id: String,
}

#[derive(Clone, Copy)]
struct CurseForgeSource {
    project_id: u32,
    file_id: u32,
}

impl DetectedSources {
    fn is_empty(&self) -> bool {
        self.modrinth.is_none() && self.curseforge.is_none()
    }

    fn merge(&mut self, other: DetectedSources) {
        if other.modrinth.is_some() {
            self.modrinth = other.modrinth;
        }
        if other.curseforge.is_some() {
            self.curseforge = other.curseforge;
        }
        if other.installed_project.is_some() {
            self.installed_project = other.installed_project;
        }
        if !other.modrinth_miss.is_unconfirmed() {
            self.modrinth_miss = other.modrinth_miss;
        }
        if !other.curseforge_miss.is_unconfirmed() {
            self.curseforge_miss = other.curseforge_miss;
        }
    }

    fn resolved_project(&self) -> Option<(&str, Cow<'_, str>)> {
        if let Some(installed) = &self.installed_project {
            return Some((&installed.source, Cow::Borrowed(&installed.project_id)));
        }
        // 只有另一平台明确未匹配时才补足安装来源。查询失败和匹配歧义都要保留原文件。
        match (self.modrinth.as_ref(), self.curseforge) {
            (Some(known), None) if self.curseforge_miss == SourceLookupMiss::NotFound => {
                Some(("modrinth", Cow::Borrowed(&known.project_id)))
            }
            (None, Some(known)) if self.modrinth_miss == SourceLookupMiss::NotFound => {
                Some(("curseforge", Cow::Owned(known.project_id.to_string())))
            }
            _ => None,
        }
    }

    fn permits_update(&self, source: &str, project_id: &str) -> bool {
        self.resolved_project()
            .is_some_and(|(resolved_source, resolved_id)| {
                resolved_source == source && resolved_id == project_id
            })
    }

    fn platform_project(&self, source: &str) -> Option<Cow<'_, str>> {
        if let Some(installed) = self.installed_project.as_ref().filter(|item| item.source == source) {
            return Some(Cow::Borrowed(&installed.project_id));
        }
        match source {
            "modrinth" => self.modrinth.as_ref().map(|item| Cow::Borrowed(item.project_id.as_str())),
            "curseforge" => self.curseforge.map(|item| Cow::Owned(item.project_id.to_string())),
            _ => None,
        }
    }

    fn legacy_identity(&self) -> (Option<String>, Option<String>, Option<String>) {
        if let Some(source) = self.modrinth.as_ref() {
            return (
                Some("modrinth".to_string()),
                Some(source.project_id.clone()),
                Some(source.version_id.clone()),
            );
        }
        if let Some(source) = self.curseforge.as_ref() {
            return (
                Some("curseforge".to_string()),
                Some(source.project_id.to_string()),
                Some(source.file_id.to_string()),
            );
        }
        (None, None, None)
    }
}

struct LocalModFile {
    file_name: String,
    cached_file_name: Option<String>,
    rel: String,
    path: PathBuf,
    enabled: bool,
    size: u64,
    modified_ms: u64,
    changed: bool,
    sources: DetectedSources,
    sha1: Option<String>,
    sha512: Option<String>,
    fingerprint: Option<u32>,
    modrinth_checked: bool,
    curseforge_checked: bool,
    mrpack_source: Option<String>,
    mrpack_downloads: Vec<String>,
}

#[derive(Clone)]
struct HashedModFile {
    index: usize,
    sha1: String,
    fingerprint: Option<u32>,
}

struct ModrinthVersionMatch {
    project_id: String,
    version_id: String,
    downloads: Vec<String>,
}

struct CurseForgeFingerprintMatch {
    project_id: u32,
    file_id: u32,
    downloads: Vec<String>,
}

struct CurseForgeFingerprintLookupResult {
    matches: HashMap<String, CurseForgeFingerprintMatch>,
    ambiguous_hashes: HashSet<String>,
    checked_hashes: HashSet<String>,
}

pub(crate) struct MrpackDownloadCacheEntry {
    pub downloads: Vec<String>,
    pub size: u64,
    pub modified_ms: u64,
    pub sha1: String,
    pub sha512: Option<String>,
    pub fingerprint: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModBulkUpdateResult {
    pub view: ModUpdateCacheView,
    pub updated: usize,
    pub failed: Vec<String>,
    pub warnings: Vec<String>,
    pub old_backups: Vec<OldModBackupInfo>,
    pub rollback_records: Vec<ModUpdateRollbackRecord>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OldModBackupInfo {
    pub file_name: String,
    pub file_identity: String,
    pub size: u64,
    pub modified_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OldModBackupSelection {
    file_name: String,
    file_identity: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ModUpdateRollbackRecord {
    pub id: String,
    pub display_name: String,
    pub old_file_name: String,
    pub old_backup_file_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    old_source: Option<RollbackCachedModSource>,
    pub new_file_name: String,
    pub new_sha1: String,
    pub updated_at_ms: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ModRollbackSuccess {
    pub id: String,
    pub display_name: String,
    pub old_file_name: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ModRollbackFailure {
    pub id: String,
    pub display_name: String,
    pub error: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModBulkRollbackResult {
    pub remaining_records: Vec<ModUpdateRollbackRecord>,
    pub succeeded: Vec<ModRollbackSuccess>,
    pub failed: Vec<ModRollbackFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_warning: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RollbackCachedModSource {
    mc_version: String,
    loader: String,
    file: CachedModFile,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingRestoredModSources {
    directory: InstanceDirectoryIdentity,
    sources: Vec<RollbackCachedModSource>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModUpdateRollbackStore {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instance_identity: Option<InstanceDirectoryIdentity>,
    #[serde(default)]
    records: Vec<ModUpdateRollbackRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_verification: Vec<UnboundModRollbackRecords>,
    #[serde(default)]
    update_plans: Vec<CachedUpdateDownloadPlan>,
    #[serde(default)]
    plan_generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_transaction: Option<ModUpdateTransactionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_manual_rollback: Option<ManualModRollbackTransaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_backup_deletion: Option<Vec<StagedModBackupDeletion>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_restored_sources: Option<PendingRestoredModSources>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnboundModRollbackRecords {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instance_identity: Option<InstanceDirectoryIdentity>,
    records: Vec<ModUpdateRollbackRecord>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StagedModBackupDeletion {
    file_name: String,
    staged_name: String,
    sha1: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_identity: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ManualModRollbackTransaction {
    moves: Vec<ManualModRollbackMove>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ManualModRollbackMove {
    from_file_name: String,
    to_file_name: String,
    sha1: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_identity: Option<InstanceDirectoryIdentity>,
}

struct PreparedModRollback {
    restore_path: PathBuf,
    moves: Vec<ManualModRollbackMove>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ModUpdateTransactionState {
    id: String,
    #[serde(default)]
    started_at_ms: u64,
    #[serde(default)]
    entries: Vec<ModUpdateTransactionEntry>,
    // 旧版日志没有创建记录，按空列表读取即可继续恢复替换操作。
    #[serde(default)]
    created_files: Vec<OnlineModCreatedFile>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct OnlineModCreatedFile {
    sub_dir: String,
    file_name: String,
    sha1: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_identity: Option<InstanceDirectoryIdentity>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ModUpdateTransactionEntry {
    record: ModUpdateRollbackRecord,
    #[serde(default)]
    old_sha1: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    old_file_identity: Option<InstanceDirectoryIdentity>,
    #[serde(default)]
    keep_new_on_recovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    new_file_identity: Option<InstanceDirectoryIdentity>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CachedUpdateDownloadPlan {
    key: String,
    update: ModUpdateInfo,
    downloads: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curseforge_file_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curseforge_file_name: Option<String>,
    source_project_id: String,
    source_version_id: String,
    source: String,
    #[serde(default)]
    published_at: String,
    checked_at_ms: u64,
}

#[derive(Clone)]
struct UpdateLookupPlan {
    update: ModUpdateInfo,
    downloads: Vec<String>,
    sha1: Option<String>,
    curseforge_file_id: Option<u32>,
    curseforge_file_name: Option<String>,
    source_project_id: String,
    source_version_id: String,
    source: String,
    published_at: String,
}

#[derive(Clone)]
struct VersionDownloadInfo {
    info: OnlineModVersionInfo,
    project_id: Option<String>,
    downloads: Vec<String>,
    sha1: Option<String>,
    published_at: String,
}

#[derive(Clone)]
struct SourceLookupFile {
    index: usize,
    file_name: String,
    enabled: bool,
    sha1: Option<String>,
    fingerprint: Option<u32>,
    modrinth: Option<ModrinthSource>,
    curseforge: Option<CurseForgeSource>,
    modrinth_checked: bool,
    curseforge_checked: bool,
    changed: bool,
}

enum OnlineRefreshEvent {
    ModrinthLookup {
        index: usize,
        source: Option<ModrinthSource>,
        downloads: Vec<String>,
    },
    CurseForgeLookup {
        index: usize,
        source: Option<CurseForgeSource>,
        downloads: Vec<String>,
        miss: SourceLookupMiss,
    },
    UpdatePlan(UpdateLookupPlan),
    Done,
}

#[derive(Clone)]
struct UpdateDownloadPlan {
    file_name: String,
    urls: Vec<String>,
    cache_urls: Vec<String>,
    sha1: Option<String>,
    source_project_id: String,
    source_version_id: String,
    source: String,
}

struct PendingModUpdate {
    request_id: String,
    update: ModUpdateInfo,
    plan: UpdateDownloadPlan,
    target_file_name: String,
    old_path: PathBuf,
    target_path: PathBuf,
    temp_path: PathBuf,
}

struct ModFileSwap {
    destination: PathBuf,
    published_identity: InstanceDirectoryIdentity,
    published_sha1: String,
    backup_path: PathBuf,
    original_path: PathBuf,
    old_snapshot: ModFileSnapshot,
    finished: bool,
}

struct PreparedModUpdate {
    rollback_record: ModUpdateRollbackRecord,
    backup_path: PathBuf,
    old_snapshot: ModFileSnapshot,
    temp_size: u64,
    temp_modified_ms: u64,
    temp_sha1: String,
    old_key: String,
    new_key: String,
    new_entry: CachedModFile,
}

struct StagedModUpdate {
    swap: ModFileSwap,
    published_file: Option<std::fs::File>,
    old_key: String,
    new_key: String,
    new_entry: CachedModFile,
}

impl StagedModUpdate {
    fn commit(mut self, cache: &mut ModUpdateCache) {
        cache.files.remove(&self.old_key);
        cache.files.insert(self.new_key, self.new_entry);
        self.swap.commit();
    }
}

#[cfg(test)]
struct ModRollbackSwap {
    backup_path: PathBuf,
    restore_path: PathBuf,
    displaced: Vec<(PathBuf, PathBuf)>,
    finished: bool,
}

#[cfg(test)]
impl ModRollbackSwap {
    fn commit(&mut self) {
        self.finished = true;
    }

    fn rollback(&mut self) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let mut errors = Vec::new();
        crate::downloader::fs::ensure_managed_path_safe(&self.restore_path)?;
        crate::downloader::fs::ensure_managed_path_safe(&self.backup_path)?;
        if self.restore_path.exists() {
            if let Err(error) = move_content_to_vacant_path(&self.restore_path, &self.backup_path) {
                errors.push(format!("撤销旧版恢复失败: {}", error));
            }
        } else {
            errors.push("撤销旧版恢复失败: 已恢复的旧版文件不存在".to_string());
        }
        if errors.is_empty() {
            if let Err(error) = restore_marked_old_mods(&self.displaced) {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

#[cfg(test)]
impl Drop for ModRollbackSwap {
    fn drop(&mut self) {
        if let Err(error) = self.rollback() {
            eprintln!("[mod-update] 自动撤销回档失败: {}", error);
        }
    }
}

impl ModFileSwap {
    fn commit(&mut self) {
        self.finished = true;
    }

    fn rollback(&mut self) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let mut errors = Vec::new();
        if let Err(error) = remove_transaction_new_file(
            &self.destination, &self.published_sha1, Some(&self.published_identity),
        ) {
            errors.push(error);
        }
        if let Err(error) = restore_verified_mod_backup(
            &self.backup_path, &self.original_path, &self.old_snapshot,
        ) {
            errors.push(error);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl Drop for ModFileSwap {
    fn drop(&mut self) {
        if let Err(error) = self.rollback() {
            eprintln!("[mod-update] 自动恢复旧版失败: {}", error);
        }
    }
}

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ModUpdateCache {
    version: u32,
    #[serde(default)]
    plan_generation: String,
    name: String,
    mc_version: String,
    loader: String,
    checked_at: u64,
    #[serde(default)]
    refreshing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skipped_files: Vec<String>,
    #[serde(default)]
    files: HashMap<String, CachedModFile>,
    #[serde(default)]
    links: Vec<ModSourceLinkInfo>,
    #[serde(default)]
    updates: Vec<ModUpdateInfo>,
}

#[derive(Default, Deserialize, Serialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachedModFile {
    file_name: String,
    pub(crate) rel: String,
    pub(crate) size: u64,
    modified_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha512: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installed_project: Option<InstalledModProject>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modrinth_project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modrinth_version_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) curseforge_project_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) curseforge_file_id: Option<u32>,
    #[serde(default)]
    modrinth_checked: bool,
    #[serde(default)]
    curseforge_checked: bool,
    #[serde(default, skip_serializing_if = "SourceLookupMiss::is_unconfirmed")]
    modrinth_miss: SourceLookupMiss,
    #[serde(default, skip_serializing_if = "SourceLookupMiss::is_unconfirmed")]
    curseforge_miss: SourceLookupMiss,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mrpack_source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) mrpack_downloads: Vec<String>,
}

fn update_tasks() -> &'static Mutex<HashSet<String>> {
    static TASKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    TASKS.get_or_init(|| Mutex::new(HashSet::new()))
}

#[tauri::command]
// 读取缓存前恢复未完成的本地事务，无需联网。
pub async fn get_mod_update_cache(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
    mc_version: String,
    loader: String,
) -> Result<ModUpdateCacheView, String> {
    let view = tokio::task::spawn_blocking(move || {
        read_mod_update_cache_view(&game_dir, &name, &mc_version, &loader, &expected_instance_identity)
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))??;
    Ok(view)
}

#[tauri::command]
pub async fn warm_mod_update_cache(
    app_handle: tauri::AppHandle,
    game_dir: String,
    name: String,
    expected_instance_identity: String,
    mc_version: String,
    loader: String,
    force_update: Option<bool>,
) -> Result<(), String> {
    let safe_name = safe_path_name(&name, "版本名")?;
    let path_input = game_dir.clone();
    let event_identity = expected_instance_identity.clone();
    let (event_game_dir, game_dir_identity, scope_key) = tokio::task::spawn_blocking(move || {
        let game_root = resolve_game_dir(&path_input);
        let identity = crate::instance::normalized_path_task_key(&game_root);
        let key = crate::instance::scoped_task_key(&path_input, &safe_name);
        (game_root.to_string_lossy().to_string(), identity, key)
    })
    .await
    .map_err(|error| format!("解析游戏目录失败: {}", error))?;
    let task_key = mod_refresh_key(&scope_key, &expected_instance_identity, &mc_version, &loader);
    if !begin_update_task(&task_key) {
        return Ok(());
    }

    tokio::spawn(async move {
        let event_name = name.clone();
        let event_mc_version = mc_version.clone();
        let event_loader = loader.clone();
        let stage_app_handle = app_handle.clone();
        let result = tokio::task::spawn_blocking(move || {
            refresh_mod_update_cache_blocking(
                &stage_app_handle,
                &game_dir,
                &name,
                &mc_version,
                &loader,
                force_update.unwrap_or(false),
                &expected_instance_identity,
            )
        })
        .await
        .map_err(|error| format!("任务失败: {}", error))
        .and_then(|result| result);

        let (status, message, view) = match result {
            Ok(view) => ("ready", view.message.clone(), Some(view)),
            Err(error) => {
                let cached_dir = event_game_dir.clone();
                let cached_name = event_name.clone();
                let cached_version = event_mc_version.clone();
                let cached_loader = event_loader.clone();
                let cached_identity = event_identity.clone();
                let view = tokio::task::spawn_blocking(move || {
                    read_mod_update_cache_view(
                        &cached_dir,
                        &cached_name,
                        &cached_version,
                        &cached_loader,
                        &cached_identity,
                    )
                })
                .await
                .ok()
                .and_then(Result::ok)
                .map(|mut view| {
                    view.refreshing = false;
                    view.refresh_warning = Some(error.clone());
                    view.message = error.clone();
                    view
                });
                ("failed", error, view)
            }
        };
        finish_update_task(&task_key);
        let _ = app_handle.emit(
            "mod-update-cache",
            ModUpdateCacheEvent {
                game_dir: event_game_dir,
                game_dir_identity,
                instance_identity: event_identity,
                name: event_name,
                mc_version: event_mc_version,
                loader: event_loader,
                status: status.to_string(),
                view,
                message,
            },
        );
    });
    Ok(())
}

#[tauri::command]
pub async fn update_mods_from_cache(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
    mc_version: String,
    loader: String,
    selected_file_names: Vec<String>,
    expected_plan_generation: String,
    selected_artifacts: Vec<ModUpdateArtifactSelection>,
    app_handle: tauri::AppHandle,
    progress_id: Option<String>,
    java_path: Option<String>,
) -> Result<ModBulkUpdateResult, String> {
    tokio::task::spawn_blocking(move || {
        let progress = progress_id.as_deref().map(|id| (&app_handle, id));
        update_mods_from_cache_blocking(
            &game_dir,
            &name,
            &mc_version,
            &loader,
            selected_file_names,
            &expected_plan_generation,
            selected_artifacts,
            &expected_instance_identity,
            progress,
            java_path.as_deref(),
        )
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))?
}

#[tauri::command]
pub async fn list_old_mod_backups(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
) -> Result<Vec<OldModBackupInfo>, String> {
    tokio::task::spawn_blocking(move || {
        list_old_mod_backups_blocking(&game_dir, &name, &expected_instance_identity)
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))?
}

#[tauri::command]
// 只允许删除自动更新打过旧版标记的文件，防止前端参数误删正常 Mod。
pub async fn delete_old_mod_backups(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
    expected_files: Vec<OldModBackupSelection>,
) -> Result<Vec<OldModBackupInfo>, String> {
    tokio::task::spawn_blocking(move || {
        delete_old_mod_backups_blocking(&game_dir, &name, &expected_instance_identity, expected_files)
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))?
}

#[tauri::command]
// 回档记录独立保存，更新结果不覆盖检测缓存。
pub async fn list_mod_update_rollbacks(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
) -> Result<Vec<ModUpdateRollbackRecord>, String> {
    tokio::task::spawn_blocking(move || {
        list_mod_update_rollbacks_blocking(&game_dir, &name, &expected_instance_identity)
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))?
}

#[tauri::command]
pub async fn rollback_mod_updates(
    game_dir: String,
    name: String,
    record_ids: Vec<String>,
    expected_instance_identity: String,
    java_path: Option<String>,
) -> Result<ModBulkRollbackResult, String> {
    tokio::task::spawn_blocking(move || {
        rollback_mod_updates_blocking(
            &game_dir, &name, &expected_instance_identity, record_ids, java_path.as_deref(),
        )
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))?
}

fn refresh_mod_update_cache_blocking(
    app_handle: &tauri::AppHandle,
    game_dir: &str,
    name: &str,
    mc_version: &str,
    loader: &str,
    force_update: bool,
    expected_instance_identity: &str,
) -> Result<ModUpdateCacheView, String> {
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let mutation_lock = checked_mod_update_lock(game_dir, name)?;
    let initial_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    let instance_dir = version_dir(&game_root, &safe_name);
    let initial_directory = hold_instance_directory(&instance_dir, expected_instance_identity)?;
    let initial_configs = lock_mod_update_runtime(&game_root, &safe_name, mc_version, loader)?;
    let mods_dir = instance_dir.join("mods");
    recover_uncommitted_mod_transaction(
        &game_root,
        &safe_name,
        &mods_dir,
        None,
        false,
        RestoreSources::Required,
    )?;
    let old_cache = load_update_cache(&game_root, &safe_name);
    let valid_old_cache = old_cache.as_ref().filter(|item| {
        item.version == UPDATE_CACHE_VERSION && cache_runtime_matches(item, mc_version, loader)
    });
    let old_file_sources = old_cache.as_ref().filter(|item| {
        (FIRST_UNAMBIGUOUS_CF_CACHE_VERSION..=UPDATE_CACHE_VERSION).contains(&item.version)
            && cache_runtime_matches(item, mc_version, loader)
    });
    let (mut files, skipped) = scan_local_mod_files_with_warnings(
        &game_root, &safe_name, old_file_sources, true,
    )?;
    let force_update = force_update
        || valid_old_cache.is_some_and(|cache| skipped_mods_changed(cache, &skipped))
        || cached_update_plan_needs_rebuild(&game_root, &safe_name, valid_old_cache)?;
    if !force_update
        && valid_old_cache.is_some_and(|cache| {
            !cache_is_stale(cache, mc_version, loader, &files, &skipped)
        })
    {
        let message = valid_old_cache
            .and_then(|cache| cache.refresh_warning.clone())
            .unwrap_or_else(|| "已读取 Mod 更新缓存".to_string());
        let mut view = cache_to_view(
            name, mc_version, loader, old_cache, &files, false, false, message,
        );
        add_skipped_mod_warning(&mut view, &skipped);
        return Ok(view);
    }
    let initial_snapshot = local_mod_snapshot(&mut files)?;
    let plan_store = load_mod_update_rollback_store(&game_root, &safe_name)?;
    let initial_plan_generation = plan_store.plan_generation;
    let previous_plans = if valid_old_cache.is_some_and(|cache| {
        !cache.plan_generation.is_empty()
            && !cache.updates.is_empty()
            && cache.plan_generation == initial_plan_generation
    }) {
        plan_store.update_plans
    } else {
        Vec::new()
    };
    drop(initial_configs);
    drop(initial_directory);
    drop(initial_guard);
    let http = mod_api_http_client_builder()
        .build()
        .map_err(|e| e.to_string())?;
    let mut refresh_warnings = Vec::new();
    let RefreshedModUpdateData {
        mut update_plans,
        mut updates,
        options,
    } = refresh_mod_update_data_with(
        valid_old_cache,
        &mut files,
        force_update,
        |files, options| {
            refresh_online_mod_data_parallel(
                app_handle,
                &game_root,
                name,
                &http,
                files,
                options.changed_only,
                options.force_missing_recheck,
                options.should_refresh_sources,
                options.should_check_updates,
                mc_version,
                loader,
                &previous_plans,
                expected_instance_identity,
            )
            .map(|(plans, warnings)| {
                refresh_warnings = warnings;
                plans
            })
        },
    )?;
    let _final_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    let _file_task = crate::instance::begin_file_task()?;
    // 同名重建后即使 Mod 内容一致，也必须丢弃原实例的检测结果。
    let _directory = hold_instance_directory(&instance_dir, expected_instance_identity)?;
    let _configs = lock_mod_update_runtime(&game_root, &safe_name, mc_version, loader)?;
    recover_uncommitted_mod_update_transaction_in_file_task(&game_root, &safe_name, &mods_dir)?;
    let current_cache = load_update_cache(&game_root, &safe_name);
    let current_plan_generation = load_mod_update_rollback_store(&game_root, &safe_name)?.plan_generation;
    require_unchanged_mod_refresh_cache(
        old_cache.as_ref(), current_cache.as_ref(), &initial_plan_generation, &current_plan_generation,
    )?;
    let (mut current_files, current_skipped) = scan_local_mod_files_with_warnings(
        &game_root, &safe_name, current_cache.as_ref(), true,
    )?;
    if current_skipped != skipped || local_mod_snapshot(&mut current_files)? != initial_snapshot {
        return Err("检测期间 Mod 文件发生变化，本次结果已丢弃，请重新检测".to_string());
    }
    // 暂时不可读的文件保留同代计划，界面只展示可核验文件。
    for previous in previous_plans.iter().filter(|plan| skipped.contains(&plan.key)) {
        updates.push(previous.update.clone());
        if options.should_check_updates {
            update_plans.push(previous.clone());
        }
    }
    sort_update_entries(&mut updates);
    let plan_generation = if options.should_check_updates {
        let generation = new_plan_generation();
        save_cached_update_plans(&game_root, &safe_name, update_plans, &generation)?;
        Some(generation)
    } else {
        valid_old_cache.map(|cache| cache.plan_generation.clone())
    };
    let refresh_warning = if options.should_check_updates {
        (!refresh_warnings.is_empty()).then(|| refresh_warnings.join("。"))
    } else {
        valid_old_cache.and_then(|cache| cache.refresh_warning.clone())
    };
    mark_files_reconciled(&mut files);
    save_update_cache_view(
        &game_root,
        &safe_name,
        name,
        mc_version,
        loader,
        &files,
        &updates,
        options.checked_at_override,
        plan_generation.as_deref(),
        refresh_warning,
        "Mod 更新缓存已刷新".to_string(),
        old_file_sources,
        &skipped,
    )
}

fn require_unchanged_mod_refresh_cache(
    initial_cache: Option<&ModUpdateCache>,
    current_cache: Option<&ModUpdateCache>,
    initial_plan_generation: &str,
    current_plan_generation: &str,
) -> Result<(), String> {
    if initial_cache.map(|cache| &cache.files) != current_cache.map(|cache| &cache.files) {
        return Err("检测期间 Mod 来源缓存已更新，请重新检测".to_string());
    }
    // 发布前检查查询开始时的计划和展示缓存代际。
    if initial_plan_generation != current_plan_generation
        || initial_cache.map(|cache| cache.plan_generation.as_str())
            != current_cache.map(|cache| cache.plan_generation.as_str())
    {
        return Err("检测期间 Mod 更新计划已变化，请重新检测".to_string());
    }
    Ok(())
}

struct ModUpdateRefreshOptions {
    changed_only: bool,
    force_missing_recheck: bool,
    should_refresh_sources: bool,
    should_check_updates: bool,
    checked_at_override: Option<u64>,
}

struct RefreshedModUpdateData {
    update_plans: Vec<CachedUpdateDownloadPlan>,
    updates: Vec<ModUpdateInfo>,
    options: ModUpdateRefreshOptions,
}

fn refresh_mod_update_data_with<F>(
    valid_old_cache: Option<&ModUpdateCache>,
    files: &mut [LocalModFile],
    force_update: bool,
    refresh_online: F,
) -> Result<RefreshedModUpdateData, String>
where
    F: FnOnce(
        &mut [LocalModFile],
        &ModUpdateRefreshOptions,
    ) -> Result<Vec<CachedUpdateDownloadPlan>, String>,
{
    let has_cache = valid_old_cache.is_some();
    let local_changed = valid_old_cache
        .map(|item| local_cache_changed(item, files))
        .unwrap_or(true);
    let update_expired = valid_old_cache.map(update_cache_expired).unwrap_or(true);
    let source_checks_pending = valid_old_cache
        .map(|cache| cache_source_checks_pending(cache, &[]))
        .unwrap_or(true);
    let should_check_updates =
        force_update || !has_cache || local_changed || update_expired || source_checks_pending;
    let force_missing_recheck = has_cache && (force_update || update_expired);
    let options = ModUpdateRefreshOptions {
        changed_only: has_cache
            && local_changed
            && !force_missing_recheck
            && !source_checks_pending,
        force_missing_recheck,
        should_refresh_sources: !has_cache
            || local_changed
            || force_missing_recheck
            || source_checks_pending,
        should_check_updates,
        checked_at_override: (!should_check_updates)
            .then(|| valid_old_cache.map(|old| old.checked_at))
            .flatten(),
    };
    let update_plans = if options.should_refresh_sources || options.should_check_updates {
        // changed_only 仅限制来源识别，版本查询仍包含未变文件，统一重建完整下载计划。
        refresh_online(files, &options)?
    } else {
        Vec::new()
    };
    let mut updates = if options.should_check_updates {
        update_plans
            .iter()
            .map(|plan| plan.update.clone())
            .collect()
    } else {
        inherit_cached_updates(valid_old_cache, files)
    };
    sort_update_entries(&mut updates);
    Ok(RefreshedModUpdateData {
        update_plans,
        updates,
        options,
    })
}

fn save_update_cache_view(
    game_root: &Path,
    safe_name: &str,
    name: &str,
    mc_version: &str,
    loader: &str,
    files: &[LocalModFile],
    updates: &[ModUpdateInfo],
    checked_at_override: Option<u64>,
    plan_generation: Option<&str>,
    refresh_warning: Option<String>,
    message: String,
    previous: Option<&ModUpdateCache>,
    skipped: &[String],
) -> Result<ModUpdateCacheView, String> {
    let mut cache = build_update_cache(name, mc_version, loader, files, updates.to_vec());
    preserve_skipped_mod_sources(&mut cache, previous, skipped);
    if let Some(checked_at) = checked_at_override {
        cache.checked_at = checked_at;
    }
    cache.plan_generation = plan_generation.unwrap_or_default().to_string();
    cache.refresh_warning = refresh_warning;
    let message = cache.refresh_warning.clone().unwrap_or(message);
    let stale = cache_is_stale(&cache, mc_version, loader, files, skipped);
    save_update_cache(game_root, safe_name, &cache)?;
    let mut view = cache_to_view_without_changed_filter(
        name,
        mc_version,
        loader,
        Some(cache),
        files,
        stale,
        false,
        message,
    );
    add_skipped_mod_warning(&mut view, skipped);
    Ok(view)
}

struct ModUpdateTempDir {
    path: PathBuf,
}

impl ModUpdateTempDir {
    fn create(mods_dir: &Path) -> Result<Self, String> {
        ensure_managed_path_safe(mods_dir)?;
        let pid = std::process::id();
        for index in 0..1000 {
            let dir_name = if index == 0 {
                format!(".oaoi-mod-update-{}", pid)
            } else {
                format!(".oaoi-mod-update-{}-{}", pid, index)
            };
            let path = mods_dir.join(dir_name);
            ensure_managed_path_safe(&path)?;
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(format!("创建 Mod 更新临时目录失败: {}", err)),
            }
        }
        Err("创建 Mod 更新临时目录失败: 名称冲突过多".to_string())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ModUpdateTempDir {
    fn drop(&mut self) {
        if ensure_managed_path_safe(&self.path).is_ok() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

struct ModUpdateCancelGuard {
    name: String,
}

impl ModUpdateCancelGuard {
    fn register(name: &str, progress_id: Option<&str>, game_dir: &str) -> Result<Self, String> {
        crate::instance::try_register_cancel_for_progress(name, progress_id, Some(game_dir))?;
        Ok(Self {
            name: name.to_string(),
        })
    }
}

impl Drop for ModUpdateCancelGuard {
    fn drop(&mut self) {
        crate::instance::unregister_cancel(&self.name);
    }
}

fn try_mod_maintenance_lock(lock: &crate::transaction_lock::TransactionLock)
    -> Result<crate::transaction_lock::TransactionGuard<'_>, String>
{
    lock.try_lock().map_err(|error| match error {
        crate::transaction_lock::LockError::Busy => "实例正在处理其他 Mod 文件任务，请稍后重试".to_string(),
        crate::transaction_lock::LockError::Failed(message) => message,
    })
}

fn update_mods_from_cache_blocking(
    game_dir: &str,
    name: &str,
    mc_version: &str,
    loader: &str,
    selected_file_names: Vec<String>,
    expected_plan_generation: &str,
    selected_artifacts: Vec<ModUpdateArtifactSelection>,
    expected_instance_identity: &str,
    progress: Option<(&tauri::AppHandle, &str)>,
    java_path: Option<&str>,
) -> Result<ModBulkUpdateResult, String> {
    let java = crate::mod_analyzer::probe_mod_java_runtime(game_dir, java_path);
    let mutation_lock = checked_mod_update_lock(game_dir, name)?;
    let _mutation_guard = try_mod_maintenance_lock(&mutation_lock)?;
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    crate::mod_manager::ensure_instance_not_running(game_dir, &safe_name)?;
    let inst_dir = version_dir(&game_root, &safe_name);
    let _directory = hold_instance_directory(&inst_dir, expected_instance_identity)?;
    lock_mod_update_runtime(&game_root, &safe_name, mc_version, loader)?;
    let mods_dir = inst_dir.join("mods");
    ensure_mod_update_paths_safe(&game_root, &safe_name, &mods_dir)?;

    // 使用实例名不允许的冒号区分批量更新与游戏下载的取消任务。
    let task_name = format!("mod-update:{safe_name}");
    let cancel_name = crate::instance::scoped_task_key(game_dir, &task_name);
    let _cancel_guard = ModUpdateCancelGuard::register(&cancel_name, progress.map(|(_, id)| id), game_dir)?;
    let notify = |stage: &str| {
        if let Some((app, id)) = progress {
            let _ = app.emit("mod-update-execution", serde_json::json!({
                "progressId": id, "stage": stage, "taskName": task_name
            }));
        }
    };
    notify("ready");
    recover_uncommitted_mod_update_transaction_in_file_task(&game_root, &safe_name, &mods_dir)?;

    let mut cache = load_update_cache(&game_root, &safe_name)
        .ok_or_else(|| "还没有可用的 Mod 更新缓存".to_string())?;
    if cache.version != UPDATE_CACHE_VERSION || !cache_runtime_matches(&cache, mc_version, loader) {
        return Err("Mod 更新缓存和当前实例不匹配，请等待后台检测完成".to_string());
    }

    let selected: HashSet<String> = selected_file_names
        .into_iter()
        .map(|name| mod_cache_key(&name))
        .collect();
    if selected.is_empty() {
        return Err("没有选择需要更新的 Mod".to_string());
    }

    let store = load_mod_update_rollback_store(&game_root, &safe_name)?;
    // 缓存刷新和执行共用实例锁，用户确认的代际必须与磁盘上的列表及计划同时一致。
    if expected_plan_generation.is_empty()
        || cache.plan_generation != expected_plan_generation
        || store.plan_generation != expected_plan_generation
    {
        return Err("Mod 更新计划已变化，请刷新后重新选择".to_string());
    }
    // 启停只改变文件名，执行计划必须使用锁内扫描的实际名称和状态。
    let (files, skipped) = scan_local_mod_files_with_warnings(
        &game_root, &safe_name, Some(&cache), false,
    )?;
    let updates = resolve_selected_cached_updates(&cache, &files, &selected)?;
    let by_name = files_by_cached_name(&files);
    let plans_by_key: HashMap<String, CachedUpdateDownloadPlan> = store
        .update_plans
        .into_iter()
        .map(|plan| {
            let name = by_name
                .get(plan.key.as_str())
                .map(|file| file.file_name.as_str())
                .unwrap_or(&plan.key);
            (mod_cache_key(name), plan)
        })
        .collect();

    validate_selected_update_artifacts(&updates, &selected_artifacts, &plans_by_key)?;
    migrate_toggled_cache_names(&mut cache, &files);

    let mut updated_keys = HashSet::new();
    let mut published_files = Vec::new();
    let mut failed = Vec::new();
    let mut warnings = Vec::new();
    let temp_dir = ModUpdateTempDir::create(&mods_dir)?;
    let mut pending: Vec<PendingModUpdate> = Vec::new();
    let mut pending_targets = BTreeMap::<_, Vec<usize>>::new();
    let allow_legacy_zip = crate::mod_analyzer::legacy_forge_accepts_zip(loader, mc_version)
        && crate::mod_analyzer::instance_accepts_legacy_forge_zip(&game_root, &safe_name);

    for update in updates {
        let key = mod_cache_key(&update.file_name);
        let cached_plan = &plans_by_key[&key];
        match prepare_single_mod_update(
            &mods_dir,
            temp_dir.path(),
            pending.len(),
            &update,
            cached_plan_to_download_plan(cached_plan)?,
            allow_legacy_zip,
        ) {
            Ok(item) => {
                let related = pending_targets
                    .entry(destination_key(&item.target_path))
                    .or_default();
                if let Some(existing) = related
                    .iter()
                    .map(|&index| &pending[index])
                    .find(|existing| same_mod_path(&existing.target_path, &item.target_path))
                {
                    failed.push(format!(
                        "{}: 目标文件名 {} 与 {} 冲突",
                        update.file_name, item.target_file_name, existing.update.file_name
                    ));
                } else {
                    related.push(pending.len());
                    pending.push(item);
                }
            }
            Err(err) => failed.push(format!("{}: {}", update.file_name, err)),
        }
    }

    if failed.is_empty() && !pending.is_empty() {
        let outcomes = download_pending_mod_updates(&cancel_name, &pending)?;
        if crate::instance::is_cancelled(&cancel_name) {
            return Err("已取消 Mod 更新".to_string());
        }
        let pending_by_id: HashMap<String, &PendingModUpdate> = pending
            .iter()
            .map(|item| (item.request_id.clone(), item))
            .collect();

        let mut downloaded = Vec::new();
        for outcome in outcomes {
            match outcome {
                DownloadOutcome::Finished(result) => {
                    let Some(item) = pending_by_id.get(&result.request_id) else {
                        failed.push(format!("未知下载任务已完成: {}", result.request_id));
                        continue;
                    };
                    downloaded.push(*item);
                }
                DownloadOutcome::Failed {
                    request_id, error, ..
                } => {
                    let file_name = pending_by_id
                        .get(&request_id)
                        .map(|item| item.update.file_name.as_str())
                        .unwrap_or(request_id.as_str());
                    failed.push(format!("{}: {}", file_name, error));
                }
            }
        }

        if failed.is_empty() && downloaded.len() != pending.len() {
            failed.push("部分 Mod 下载任务没有返回结果".to_string());
        }

        if failed.is_empty() {
            let mut prepared_updates = Vec::with_capacity(downloaded.len());
            let cancel_flag = crate::instance::install_cancel_flag(&cancel_name);
            for item in downloaded {
                match prepare_staged_mod_update(&cache, item, cancel_flag.as_deref()) {
                    Ok(prepared) => prepared_updates.push((item, prepared)),
                    Err(error) => {
                        failed.push(format!("{}: {}", item.update.file_name, error));
                        break;
                    }
                }
            }

            if failed.is_empty() {
                // 下载期间允许调整实例；发布前重读并持有继承链，阻止在旧配置上提交。
                let _configs = lock_mod_update_runtime(&game_root, &safe_name, mc_version, loader)?;
                match apply_validated_mod_updates(
                    &game_root,
                    &safe_name,
                    &mods_dir,
                    loader,
                    mc_version,
                    prepared_updates,
                    &java,
                    || {
                        crate::instance::begin_install_commit(&cancel_name)?;
                        notify("committing");
                        Ok(())
                    },
                ) {
                    Ok(staged_updates) => {
                        for mut staged in staged_updates {
                            published_files.extend(staged.published_file.take());
                            updated_keys.insert(staged.old_key.clone());
                            staged.commit(&mut cache);
                        }
                    }
                    Err(errors) => {
                        if crate::instance::is_cancelled(&cancel_name) {
                            return Err(crate::instance::install_stop_error(
                                &cancel_name, "已取消 Mod 更新".to_string(),
                            ));
                        }
                        failed.extend(errors);
                        recover_uncommitted_mod_update_transaction_in_file_task(
                            &game_root, &safe_name, &mods_dir,
                        )?;
                    }
                }
            }
        }
    }

    cache
        .updates
        .retain(|update| !updated_keys.contains(&mod_cache_key(&update.file_name)));
    if !updated_keys.is_empty() {
        let stored_keys = updated_keys
            .iter()
            .filter_map(|key| plans_by_key.get(key).map(|plan| plan.key.clone()))
            .collect();
        if let Err(error) = remove_cached_update_plans(&game_root, &safe_name, &stored_keys) {
            warnings.push(format!("Mod 已更新，但清理更新缓存失败: {}", error));
        }
    }
    let (files, mut next_cache, skipped) =
        match scan_local_mod_files_with_warnings(&game_root, &safe_name, Some(&cache), false) {
            Ok((files, skipped)) => {
                let mut next_cache =
                    build_update_cache(name, mc_version, loader, &files, cache.updates.clone());
                preserve_skipped_mod_sources(&mut next_cache, Some(&cache), &skipped);
                (files, next_cache, skipped)
            }
            Err(error) => {
                warnings.push(format!("Mod 已更新，但刷新本地文件列表失败: {}", error));
                (Vec::new(), cache.clone(), skipped)
            }
        };
    next_cache.checked_at = cache.checked_at;
    next_cache.plan_generation = cache.plan_generation;
    next_cache.refresh_warning = cache.refresh_warning;
    if !updated_keys.is_empty() {
        // 安装提交后保存实际新版身份，保留原检测时间的语义并触发下次重新检测。
        next_cache.checked_at = 0;
        if let Err(error) = save_update_cache(&game_root, &safe_name, &next_cache) {
            warnings.push(format!("Mod 已更新，但保存新版来源失败: {}", error));
        }
    }
    let mut view = cache_to_view_without_changed_filter(
        name,
        mc_version,
        loader,
        Some(next_cache),
        &files,
        false,
        false,
        "Mod 已更新".to_string(),
    );
    add_skipped_mod_warning(&mut view, &skipped);

    let old_backups = match list_old_mod_backups_in_dir(&mods_dir) {
        Ok(backups) => backups,
        Err(error) => {
            warnings.push(format!("Mod 已更新，但读取旧版备份失败: {}", error));
            Vec::new()
        }
    };
    let rollback_records =
        match list_mod_update_rollbacks_for_paths(&game_root, &safe_name, &mods_dir) {
            Ok(records) => records,
            Err(error) => {
                warnings.push(format!("Mod 已更新，但读取回档记录失败: {}", error));
                Vec::new()
            }
        };

    Ok(ModBulkUpdateResult {
        view,
        updated: updated_keys.len(),
        failed,
        warnings,
        old_backups,
        rollback_records,
    })
}

fn resolve_selected_cached_updates(
    cache: &ModUpdateCache,
    files: &[LocalModFile],
    selected: &HashSet<String>,
) -> Result<Vec<ModUpdateInfo>, String> {
    let mut updates = Vec::new();
    let mut resolved_keys = HashSet::new();
    let by_name = files_by_cached_name(files);
    for update in &cache.updates {
        let file = by_name.get(update.file_name.as_str());
        let key = mod_cache_key(
            file.map(|file| file.file_name.as_str())
                .unwrap_or(&update.file_name),
        );
        if !selected.contains(&key) || !resolved_keys.insert(key) {
            continue;
        }
        let file =
            file.ok_or_else(|| format!("Mod 文件已不存在: {}，请重新检测更新", update.file_name))?;
        if file.changed {
            return Err(format!(
                "Mod 文件内容已发生变化: {}，请重新检测更新",
                file.file_name
            ));
        }
        let mut current = update.clone();
        current.file_name = file.file_name.clone();
        current.enabled = file.enabled;
        updates.push(current);
    }
    if updates.is_empty() || resolved_keys.len() != selected.len() {
        return Err("选择的 Mod 已不在更新缓存里，请重新检测更新".to_string());
    }
    Ok(updates)
}

fn validate_selected_update_artifacts(
    updates: &[ModUpdateInfo],
    selections: &[ModUpdateArtifactSelection],
    plans: &HashMap<String, CachedUpdateDownloadPlan>,
) -> Result<(), String> {
    let selections_by_key: HashMap<_, _> = selections
        .iter()
        .map(|selection| (mod_cache_key(&selection.file_name), selection))
        .collect();
    if selections.len() != updates.len() || selections_by_key.len() != updates.len() {
        return Err("选择的 Mod 和下载文件不一致，请刷新后重新选择".to_string());
    }
    for update in updates {
        let key = mod_cache_key(&update.file_name);
        let artifact_matches = selections_by_key.get(&key).is_some_and(|selection| {
            selection.matches_update(update)
                && plans
                    .get(&key)
                    .is_some_and(|plan| selection.matches_update(&plan.update))
        });
        if !artifact_matches {
            return Err(format!(
                "{} 的下载文件已变化，请刷新后重新选择",
                update.file_name
            ));
        }
    }
    Ok(())
}

fn prepare_single_mod_update(
    mods_dir: &Path,
    temp_dir: &Path,
    index: usize,
    update: &ModUpdateInfo,
    plan: UpdateDownloadPlan,
    allow_legacy_zip: bool,
) -> Result<PendingModUpdate, String> {
    if !is_mod_update_archive(&plan.file_name, allow_legacy_zip) {
        return Err("Mod 更新文件必须是 JAR，旧版 Forge 才能使用 ZIP".to_string());
    }
    let target_file_name = target_update_file_name(update, &plan.file_name);
    let safe_target = safe_path_name(&target_file_name, "文件名")?;
    let old_file_name = safe_path_name(&update.file_name, "文件名")?;
    let old_path = mods_dir.join(&old_file_name);
    let target_path = mods_dir.join(&safe_target);
    ensure_managed_path_safe(&old_path)?;
    ensure_managed_path_safe(&target_path)?;
    if target_path.exists() && !same_mod_path(&target_path, &old_path) {
        return Err(format!("目标文件已存在，拒绝覆盖其他 Mod: {}", safe_target));
    }
    let temp_path = temp_dir.join(format!("{}.download", safe_target));
    ensure_managed_path_safe(&temp_path)?;
    Ok(PendingModUpdate {
        request_id: format!("mod-update-file-{}", index),
        update: update.clone(),
        plan,
        target_file_name: safe_target,
        old_path,
        target_path,
        temp_path,
    })
}

fn mod_update_download_options() -> DownloadEngineOptions {
    let mut options = DownloadEngineOptions::default();
    options.max_global_connections = DownloadEngineOptions::default_global_connection_limit();
    options.max_active_files = MOD_UPDATE_DOWNLOAD_WORKERS;
    options.max_connections_per_file = 8;
    options.candidate_low_speed_limit = 32 * 1024;
    options
}

fn mod_update_download_candidates(urls: Vec<String>, sha1: Option<&str>) -> Vec<String> {
    let has_digest = sha1.is_some_and(|hash| hash.len() == 40 && hash.bytes().all(|c| c.is_ascii_hexdigit()));
    crate::modpack::download_mirror::ordered_mod_download_urls(urls, false, has_digest)
}

fn build_mod_update_download_request(item: &PendingModUpdate) -> DownloadRequest {
    let candidates = mod_update_download_candidates(item.plan.urls.clone(), item.plan.sha1.as_deref())
        .into_iter()
        .map(DownloadCandidate::new)
        .collect::<Vec<_>>();
    let mut request = DownloadRequest::new(item.request_id.clone(), candidates, &item.temp_path)
        .with_max_size(MAX_MODPACK_ENTRY_SIZE);
    if item.update.file_size > 0 {
        request = request.with_expected_size(item.update.file_size);
    }
    if let Some(sha1) = item.plan.sha1.as_deref() {
        request = request.with_expected_sha1(sha1.trim().to_string());
    } else {
        request = request.with_platform_cdn_only();
    }
    request
}

fn download_pending_mod_updates(
    cancel_name: &str,
    pending: &[PendingModUpdate],
) -> Result<Vec<DownloadOutcome>, String> {
    let options = mod_update_download_options();
    let pool = crate::instance::install_download_pool(cancel_name, options.max_global_connections);
    let manager = DownloadManager::with_options_and_pool(options, pool)?;
    let _manager_registration = crate::instance::register_download_manager(cancel_name, &manager);
    let requests = pending
        .iter()
        .map(build_mod_update_download_request)
        .collect::<Vec<_>>();
    Ok(manager.download_many(requests, move |event| {
        if let DownloadEvent::FileFailed {
            request_id, error, ..
        } = event
        {
            eprintln!("[mod-update] 下载失败: {} -> {}", request_id, error);
        }
    }))
}

fn prepare_staged_mod_update(
    cache: &ModUpdateCache,
    item: &PendingModUpdate,
    cancel: Option<&AtomicBool>,
) -> Result<PreparedModUpdate, String> {
    let old_snapshot = validate_pending_old_file(cache, item, cancel)?;
    if !is_mod_update_archive(&item.plan.file_name, false)
        && !crate::mod_analyzer::is_legacy_forge_zip_mod(&item.temp_path)?
    {
        return Err("更新文件不是可识别的旧版 Forge Mod ZIP".to_string());
    }
    let (sha1, sha512, fingerprint, size) =
        crate::modpack_export::hash_update_candidate_with_cancel(&item.temp_path, cancel)?;
    if item
        .plan
        .sha1
        .as_deref()
        .is_some_and(|expected| !expected.eq_ignore_ascii_case(&sha1))
    {
        return Err(format!(
            "sha1 不匹配: expected {}, got {}",
            item.plan.sha1.as_deref().unwrap_or(""),
            sha1
        ));
    }
    let metadata = std::fs::metadata(&item.temp_path).map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() != size {
        return Err("新版 Mod 临时文件在校验期间发生变化".to_string());
    }
    let modified_ms = metadata
        .modified()
        .ok()
        .map(system_time_ms)
        .unwrap_or_default();
    let old_file_name = item
        .old_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "旧版 Mod 文件名无效".to_string())?;
    let backup_path = next_old_mod_backup_path(&item.old_path, old_file_name)?;
    let old_key = mod_cache_key(&item.update.file_name);
    let old_entry = cache.files.get(&old_key);
    let updated_at_ms = now_ms();
    let rollback_record = ModUpdateRollbackRecord {
        id: mod_update_rollback_id(
            &item.update.file_name,
            &item.target_file_name,
            updated_at_ms,
        ),
        display_name: item.update.display_name.clone(),
        old_file_name: item.update.file_name.clone(),
        old_backup_file_name: backup_path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .ok_or_else(|| "旧版 Mod 备份文件名无效".to_string())?,
        old_sha1: Some(old_snapshot.sha1.clone()),
        old_source: old_entry.and_then(|file| rollback_source_snapshot(cache, file, &old_snapshot.sha1)),
        new_file_name: item.target_file_name.clone(),
        new_sha1: sha1.clone(),
        updated_at_ms,
    };

    let temp_sha1 = sha1.clone();
    let new_entry = updated_cache_file(
        &item.plan,
        &item.target_file_name,
        size,
        modified_ms,
        sha1,
        sha512,
        fingerprint,
        old_entry,
    );
    Ok(PreparedModUpdate {
        rollback_record,
        backup_path,
        old_snapshot,
        temp_size: size,
        temp_modified_ms: modified_ms,
        temp_sha1,
        old_key,
        new_key: mod_cache_key(&item.target_file_name),
        new_entry,
    })
}

fn apply_prepared_mod_update(
    item: &PendingModUpdate,
    prepared: PreparedModUpdate,
) -> Result<StagedModUpdate, String> {
    validate_prepared_temp_file(item, &prepared)?;
    let swap = replace_downloaded_file_with_backup(
        &item.temp_path,
        &item.target_path,
        &item.old_path,
        &prepared.backup_path,
        &prepared.temp_sha1,
        &prepared.old_snapshot,
    )?;
    Ok(StagedModUpdate {
        swap,
        published_file: None,
        old_key: prepared.old_key,
        new_key: prepared.new_key,
        new_entry: prepared.new_entry,
    })
}

fn apply_validated_mod_updates(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    loader: &str,
    mc_version: &str,
    prepared_updates: Vec<(&PendingModUpdate, PreparedModUpdate)>,
    java: &crate::mod_analyzer::ModJavaRuntime,
    before_write: impl FnOnce() -> Result<(), String>,
) -> Result<Vec<StagedModUpdate>, Vec<String>> {
    // 先校验整批替换后的依赖集合，缺前置时不创建事务、不替换旧文件。
    let replacements = prepared_updates
        .iter()
        .map(|(item, _)| {
            (
                item.old_path.clone(),
                item.temp_path.clone(),
                item.target_path.clone(),
            )
        })
        .collect::<Vec<_>>();
    crate::mod_analyzer::validate_mod_update_dependencies(
        game_root,
        safe_name,
        loader,
        mc_version,
        &replacements,
        java,
    )
    .map_err(|error| vec![format!("更新后的前置依赖不满足，未替换任何 Mod: {}", error)])?;
    apply_prepared_mod_updates(game_root, safe_name, mods_dir, prepared_updates, before_write)
}

fn apply_prepared_mod_updates(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    prepared_updates: Vec<(&PendingModUpdate, PreparedModUpdate)>,
    before_write: impl FnOnce() -> Result<(), String>,
) -> Result<Vec<StagedModUpdate>, Vec<String>> {
    let transaction = ModUpdateTransactionState {
        id: new_mod_update_transaction_id(),
        started_at_ms: now_ms(),
        created_files: Vec::new(),
        entries: prepared_updates
            .iter()
            .map(|(item, prepared)| Ok(ModUpdateTransactionEntry {
                record: prepared.rollback_record.clone(),
                old_sha1: prepared.old_snapshot.sha1.clone(),
                old_file_identity: Some(prepared.old_snapshot.identity.clone()),
                keep_new_on_recovery: false,
                new_file_identity: Some(required_regular_file_identity(&item.temp_path)?),
            }))
            .collect::<Result<Vec<_>, String>>()
            .map_err(|error| vec![error])?,
    };
    let records = transaction
        .entries
        .iter()
        .map(|entry| entry.record.clone())
        .collect::<Vec<_>>();
    let record_ids = records
        .iter()
        .map(|record| record.id.clone())
        .collect::<HashSet<_>>();
    let store_lock = mod_update_store_lock(game_root, safe_name).map_err(|error| vec![error])?;
    let _store_guard = store_lock
        .lock()
        .map_err(|_| vec!["Mod 更新回档存储锁已损坏".to_string()])?;
    let mut store = load_mod_update_rollback_store_unlocked(game_root, safe_name)
        .map_err(|error| vec![format!("读取批量更新回档记录失败: {}", error)])?;
    if store.active_transaction.is_some() || store.active_manual_rollback.is_some() {
        return Err(vec![
            "检测到尚未恢复的 Mod 更新事务，请重新进入实例后再试".to_string()
        ]);
    }
    // 预检可取消，从写事务日志起进入提交阶段。
    before_write().map_err(|error| vec![error])?;
    merge_mod_update_rollback_records(&mut store, records);
    store.active_transaction = Some(transaction.clone());
    save_mod_update_rollback_store_unlocked(game_root, safe_name, &store)
        .map_err(|error| vec![format!("保存批量更新事务失败: {}", error)])?;

    let mut staged_updates = Vec::with_capacity(prepared_updates.len());
    let mut errors = Vec::new();
    for (item, prepared) in prepared_updates {
        match apply_prepared_mod_update(item, prepared) {
            Ok(staged) => staged_updates.push(staged),
            Err(error) => {
                errors.push(format!("{}: {}", item.update.file_name, error));
                break;
            }
        }
    }
    if errors.is_empty() {
        let mut persist = || {
            let _backups = staged_updates.iter().map(|staged| {
                let swap = &staged.swap;
                let mut file = crate::downloader::fs::open_stable_read(&swap.backup_path)?;
                if mod_file_snapshot(&swap.backup_path, &mut file, None)? != swap.old_snapshot {
                    return Err(format!("提交前旧版 Mod 备份已发生变化: {}", swap.backup_path.display()));
                }
                Ok(file)
            }).collect::<Result<Vec<_>, String>>()?;
            // 保持整批目标只读，直至持久化日志及新版缓存都使用通过校验的文件。
            let files = staged_updates.iter().zip(&transaction.entries).map(|(staged, entry)| {
                let path = &staged.swap.destination;
                let mut file = crate::downloader::fs::open_stable_read(path)?;
                let identity = required_regular_file_identity(path)?;
                if entry.new_file_identity.as_ref() != Some(&identity)
                    || !crate::downloader::fs::hash_reader_sha1(&mut file, None)?.eq_ignore_ascii_case(&entry.record.new_sha1)
                {
                    return Err(format!("提交前新版 Mod 已被修改，现场已保留: {}", path.display()));
                }
                Ok(file)
            }).collect::<Result<Vec<_>, String>>()?;
            store.active_transaction = None;
            save_mod_update_rollback_store_unlocked(game_root, safe_name, &store)?;
            Ok::<_, String>(files)
        };
        match persist() {
            Ok(files) => {
                for (staged, file) in staged_updates.iter_mut().zip(files) {
                    staged.published_file = Some(file);
                    staged.swap.commit();
                }
                return Ok(staged_updates);
            }
            Err(error) => {
                errors.push(format!("提交批量更新事务失败: {}", error));
            }
        }
    }

    // 文件失败时先撤销已完成替换，再清理已经失效的预写记录。
    let rollback_errors = rollback_staged_mod_updates(&mut staged_updates);
    if !rollback_errors.is_empty() {
        errors.push(format!(
            "批量更新自动回滚不完整: {}",
            rollback_errors.join("; ")
        ));
    }
    let retained = retain_recoverable_mod_update_records(&mut store, mods_dir, &record_ids);
    store.active_transaction = if rollback_errors.is_empty() && retained == 0 {
        None
    } else {
        Some(transaction)
    };
    match save_mod_update_rollback_store_unlocked(game_root, safe_name, &store) {
        Ok(()) if retained > 0 => errors.push(format!(
            "已保留 {} 条可恢复记录，请在回档列表中处理",
            retained
        )),
        Ok(()) => {}
        Err(error) => errors.push(format!("清理未完成的回档记录失败: {}", error)),
    }
    Err(errors)
}

fn rollback_staged_mod_updates(staged_updates: &mut [StagedModUpdate]) -> Vec<String> {
    let mut errors = Vec::new();
    for staged in staged_updates.iter_mut().rev() {
        if let Err(error) = staged.swap.rollback() {
            errors.push(error);
        }
    }
    errors
}

fn validate_pending_old_file(
    cache: &ModUpdateCache,
    item: &PendingModUpdate,
    cancel: Option<&AtomicBool>,
) -> Result<ModFileSnapshot, String> {
    let key = mod_cache_key(&item.update.file_name);
    let cached = cache
        .files
        .get(&key)
        .ok_or_else(|| "旧版 Mod 已不在更新缓存中，请重新检测更新".to_string())?;
    let mut file = crate::downloader::fs::open_stable_read(&item.old_path)?;
    let metadata = file.metadata().map_err(|e| format!("读取旧版 Mod 失败: {}", e))?;
    if !metadata.is_file() {
        return Err("旧版 Mod 已不再是文件，请重新检测更新".to_string());
    }
    let modified_ms = metadata
        .modified()
        .ok()
        .map(system_time_ms)
        .unwrap_or_default();
    let snapshot = mod_file_snapshot(&item.old_path, &mut file, cancel)?;
    if !cached_file_identity_matches(cached, metadata.len(), modified_ms, &snapshot.sha1) {
        return Err("旧版 Mod 在下载期间已发生变化，请重新检测更新".to_string());
    }
    if !same_mod_path(&item.target_path, &item.old_path) && item.target_path.exists() {
        return Err(format!(
            "目标文件在下载期间已出现，拒绝覆盖其他 Mod: {}",
            item.target_file_name
        ));
    }
    Ok(snapshot)
}

fn validate_prepared_temp_file(
    item: &PendingModUpdate,
    prepared: &PreparedModUpdate,
) -> Result<(), String> {
    let before = std::fs::metadata(&item.temp_path)
        .map_err(|e| format!("读取新版 Mod 临时文件失败: {}", e))?;
    if !before.is_file()
        || before.len() != prepared.temp_size
        || before
            .modified()
            .ok()
            .map(system_time_ms)
            .unwrap_or_default()
            != prepared.temp_modified_ms
    {
        return Err("新版 Mod 临时文件在准备后发生变化".to_string());
    }
    let actual_sha1 = crate::downloader::fs::hash_file_sha1(&item.temp_path)?;
    let after = std::fs::metadata(&item.temp_path)
        .map_err(|e| format!("再次读取新版 Mod 临时文件失败: {}", e))?;
    let after_modified_ms = after
        .modified()
        .ok()
        .map(system_time_ms)
        .unwrap_or_default();
    if !after.is_file()
        || after.len() != prepared.temp_size
        || after_modified_ms != prepared.temp_modified_ms
        || !actual_sha1.eq_ignore_ascii_case(&prepared.temp_sha1)
    {
        return Err("新版 Mod 临时文件在准备后发生变化".to_string());
    }
    Ok(())
}

fn target_update_file_name(update: &ModUpdateInfo, latest_file_name: &str) -> String {
    let base = strip_disabled_suffix_case_insensitive(latest_file_name).unwrap_or(latest_file_name);
    if update.enabled {
        base.to_string()
    } else {
        format!("{}.disabled", base)
    }
}

fn is_mod_update_archive(file_name: &str, allow_legacy_zip: bool) -> bool {
    crate::mod_analyzer::is_mod_archive_name(toggle_base(file_name), allow_legacy_zip)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModFileSnapshot {
    pub(crate) identity: InstanceDirectoryIdentity,
    pub(crate) sha1: String,
}

pub(crate) fn opened_mod_file_identity(
    path: &Path,
    file: &std::fs::File,
) -> Result<InstanceDirectoryIdentity, String> {
    let metadata = file.metadata().map_err(|error| format!("读取 Mod 文件信息失败: {error}"))?;
    check_identity_metadata(path, &metadata, false)?;
    #[cfg(windows)]
    return windows_identity_of_handle(file, &metadata);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(InstanceDirectoryIdentity {
            volume: metadata.dev(),
            file_id: u128::from(metadata.ino()).to_le_bytes(),
            created: metadata.created().ok(),
        })
    }
}

pub(crate) fn mod_file_snapshot(
    path: &Path,
    file: &mut std::fs::File,
    cancel: Option<&AtomicBool>,
) -> Result<ModFileSnapshot, String> {
    use std::io::Seek;

    let identity = opened_mod_file_identity(path, file)?;
    file.rewind().map_err(|error| format!("读取 Mod 文件摘要失败: {error}"))?;
    let sha1 = crate::downloader::fs::hash_reader_sha1(file, cancel)?;
    Ok(ModFileSnapshot { identity, sha1 })
}

pub(crate) fn backup_identified_online_mod(
    source: &Path,
    expected: &ModFileSnapshot,
    cancel: Option<&AtomicBool>,
    prepare: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    let mut file = open_mod_to_rename(source)?;
    if mod_file_snapshot(source, &mut file, cancel)? != *expected {
        return Err(format!("待替换的 Mod 已发生变化，已保留文件: {}", source.display()));
    }
    // 登记旧文件后，借同一 Windows 句柄生成备份。
    let backup = prepare()?;
    move_opened_mod_to_vacant_path(source, &file, &backup)
        .map_err(|error| format!("备份旧版 Mod 失败 {}: {error}", source.display()))?;
    Ok(backup)
}

pub(crate) fn open_mod_to_rename(source: &Path) -> Result<std::fs::File, String> {
    ensure_managed_path_safe(source)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const GENERIC_READ: u32 = 0x8000_0000;
        const DELETE: u32 = 0x0001_0000;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        std::fs::OpenOptions::new()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(source)
            .map_err(|error| format!("无法锁定待移动的 Mod {}: {error}", source.display()))
    }
    #[cfg(not(windows))]
    crate::downloader::fs::open_stable_read(source)
}

pub(crate) fn move_opened_mod_to_vacant_path(
    _source: &Path, _file: &std::fs::File, destination: &Path,
) -> Result<(), String> {
    ensure_managed_path_safe(destination)?;
    #[cfg(windows)]
    let moved = rename_opened_mod_to_vacant_path(_file, destination);
    #[cfg(not(windows))]
    let moved = move_content_to_vacant_path(_source, destination);
    moved.map_err(|error| error.to_string())
}

#[cfg(windows)]
fn rename_opened_mod_to_vacant_path(
    file: &std::fs::File,
    destination: &Path,
) -> std::io::Result<()> {
    use std::mem::{offset_of, size_of};
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[repr(C)]
    struct FileRenameInfo {
        flags: u32,
        root_directory: RawHandle,
        file_name_length: u32,
        file_name: [u16; 1],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileInformationByHandle(
            file: RawHandle,
            class: i32,
            info: *const std::ffi::c_void,
            bytes: u32,
        ) -> i32;
    }

    let path = crate::windows_paths::extended_path_wide(destination)?;
    // 缓冲区按 HANDLE 对齐并含文件名结束符。标志为零，禁止覆盖。
    let name_start = offset_of!(FileRenameInfo, file_name);
    let bytes = (name_start + path.len() * size_of::<u16>()).max(size_of::<FileRenameInfo>());
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FileRenameInfo>();
    let result = unsafe {
        (*info).file_name_length = ((path.len() - 1) * size_of::<u16>()) as u32;
        std::ptr::copy_nonoverlapping(path.as_ptr(), buffer.as_mut_ptr().cast::<u8>()
            .add(name_start).cast::<u16>(), path.len());
        const FILE_RENAME_INFO_CLASS: i32 = 3;
        SetFileInformationByHandle(file.as_raw_handle(), FILE_RENAME_INFO_CLASS, info.cast(), bytes as u32)
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn move_content_to_vacant_path(source: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows_paths::move_path_to_vacant_name(source, target)
    }
    #[cfg(not(windows))]
    {
        match std::fs::symlink_metadata(target) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::rename(source, target)
            }
            Err(error) => Err(error),
            Ok(_) => Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists)),
        }
    }
}

fn replace_downloaded_file_with_backup(
    tmp: &Path,
    dest: &Path,
    old_path: &Path,
    backup_path: &Path,
    expected_sha1: &str,
    old_snapshot: &ModFileSnapshot,
) -> Result<ModFileSwap, String> {
    for path in [tmp, dest, old_path, backup_path] {
        ensure_managed_path_safe(path)?;
    }
    if backup_path.exists() {
        return Err("旧版 Mod 备份路径已被占用，请重新检测更新".to_string());
    }
    let published_identity = required_regular_file_identity(tmp)?;
    backup_identified_online_mod(old_path, old_snapshot, None, || Ok(backup_path.to_path_buf()))?;
    match move_content_to_vacant_path(tmp, dest) {
        Ok(()) => Ok(ModFileSwap {
            destination: dest.to_path_buf(),
            published_identity,
            published_sha1: expected_sha1.to_string(),
            backup_path: backup_path.to_path_buf(),
            original_path: old_path.to_path_buf(),
            old_snapshot: old_snapshot.clone(),
            finished: false,
        }),
        Err(error) => match restore_verified_mod_backup(backup_path, old_path, old_snapshot) {
            Ok(()) => Err(format!("替换文件失败: {}", error)),
            Err(restore_error) => Err(format!("替换文件失败: {}; {}", error, restore_error)),
        },
    }
}

fn restore_verified_mod_backup(
    backup: &Path, original: &Path, expected: &ModFileSnapshot,
) -> Result<(), String> {
    let mut file = open_mod_to_rename(backup)?;
    verify_recovery_mod(backup, &mut file, &expected.sha1, Some(&expected.identity), "旧版备份")?;
    move_opened_mod_to_vacant_path(backup, &file, original)
        .map_err(|error| format!("恢复 {} 失败: {}", original.display(), error))
}

#[cfg(test)]
fn restore_after_swap_failure(error: String, backups: &[(PathBuf, PathBuf)]) -> String {
    match restore_marked_old_mods(backups) {
        Ok(()) => error,
        Err(restore_error) => format!("{}; {}", error, restore_error),
    }
}

#[cfg(test)]
fn restore_marked_old_mods(backups: &[(PathBuf, PathBuf)]) -> Result<(), String> {
    let mut errors = Vec::new();
    for (backup, original) in backups.iter().rev() {
        if let Err(error) =
            ensure_managed_path_safe(backup).and_then(|_| ensure_managed_path_safe(original))
        {
            errors.push(error);
            continue;
        }
        if original.exists() {
            errors.push(format!("恢复目标已存在: {}", original.display()));
            continue;
        }
        if let Err(error) = move_content_to_vacant_path(backup, original) {
            errors.push(format!("恢复 {} 失败: {}", original.display(), error));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn next_old_mod_backup_path(path: &Path, file_name: &str) -> Result<PathBuf, String> {
    ensure_managed_path_safe(path)?;
    let Some(parent) = path.parent() else {
        return Err("旧版 Mod 路径无效".to_string());
    };
    for index in 0..1000 {
        let backup_name = if index == 0 {
            format!("{}{}", file_name, OLD_MOD_SUFFIX)
        } else {
            format!("{}.{}{}", file_name, index, OLD_MOD_SUFFIX)
        };
        let candidate = parent.join(backup_name);
        ensure_managed_path_safe(&candidate)?;
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err("旧版 Mod 备份名称冲突过多".to_string())
}

fn list_old_mod_backups_blocking(
    game_dir: &str,
    name: &str,
    expected_instance_identity: &str,
) -> Result<Vec<OldModBackupInfo>, String> {
    let mutation_lock = checked_mod_update_lock(game_dir, name)?;
    let _mutation_guard = try_mod_maintenance_lock(&mutation_lock)?;
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let instance_dir = version_dir(&game_root, &safe_name);
    require_published_instance_token(&instance_dir, expected_instance_identity)?;
    let mods_dir = instance_dir.join("mods");
    recover_uncommitted_mod_update_transaction(&game_root, &safe_name, &mods_dir)?;
    let backups = list_old_mod_backups_in_dir(&mods_dir)?;
    require_instance_directory_token(&instance_dir, expected_instance_identity)?;
    Ok(backups)
}

fn list_old_mod_backups_in_dir(mods_dir: &Path) -> Result<Vec<OldModBackupInfo>, String> {
    ensure_managed_path_safe(mods_dir)?;
    if !mods_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut backups = Vec::new();
    for entry in std::fs::read_dir(&mods_dir).map_err(|e| e.to_string())? {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
        else {
            continue;
        };
        if !is_old_mod_backup_name(&file_name) {
            continue;
        }
        let Some((identity, metadata)) = file_system_snapshot(&path, false)? else {
            continue;
        };
        backups.push(OldModBackupInfo {
            file_name,
            file_identity: regular_snapshot_token(&identity, &metadata),
            size: metadata.len(),
            modified_ms: metadata
                .modified()
                .ok()
                .map(system_time_ms)
                .unwrap_or_default(),
        });
    }
    backups.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms));
    Ok(backups)
}

fn delete_old_mod_backups_blocking(
    game_dir: &str,
    name: &str,
    expected_instance_identity: &str,
    expected_files: Vec<OldModBackupSelection>,
) -> Result<Vec<OldModBackupInfo>, String> {
    let mutation_lock = checked_mod_update_lock(game_dir, name)?;
    let _mutation_guard = try_mod_maintenance_lock(&mutation_lock)?;
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let instance_dir = version_dir(&game_root, &safe_name);
    let directory = require_published_instance_token(&instance_dir, expected_instance_identity)?;
    let _instance_guard = hold_instance_directory(&instance_dir, expected_instance_identity)?;
    crate::mod_manager::ensure_instance_not_running(game_dir, &safe_name)?;
    let mods_dir = instance_dir.join("mods");
    let _file_task = crate::instance::begin_file_task()?;
    recover_uncommitted_mod_update_transaction_in_file_task(&game_root, &safe_name, &mods_dir)?;
    require_instance_directory_token(&instance_dir, expected_instance_identity)?;

    let mut seen = HashSet::new();
    let mut selected_paths = Vec::new();
    for selected in expected_files {
        let file_name = safe_path_name(&selected.file_name, "文件名")?;
        if !is_old_mod_backup_name(&file_name) {
            return Err(format!("拒绝删除非旧版 Mod 文件: {}", file_name));
        }
        let original = mods_dir.join(&file_name);
        require_old_mod_backup_token(&original, &selected.file_identity)?;
        let identity = original.canonicalize().map_err(|error| error.to_string())?;
        if seen.insert(identity) {
            selected_paths.push((file_name, original, selected.file_identity));
        }
    }
    if selected_paths.is_empty() {
        return list_old_mod_backups_in_dir(&mods_dir);
    }

    let requested_count = selected_paths.len();
    let describe = |count, reason| format!("已删除 {count}/{requested_count} 个旧版 Mod。{reason}");
    let mut entries = Vec::new();
    let mut held_files = Vec::new();
    let mut errors = Vec::new();
    for (file_name, original, file_identity) in selected_paths {
        // 被占用的备份留在原位。其余文件的核验和暂存使用同一批句柄。
        let mut file = match open_mod_to_rename(&original) {
            Ok(file) => file,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        require_open_backup_token(&original, &file, &file_identity)?;
        let sha1 = crate::downloader::fs::hash_reader_sha1(&mut file, None)?;
        let staged_name = format!(".oaoi-delete-{:032x}", rand::random::<u128>());
        let staged = mods_dir.join(&staged_name);
        ensure_managed_path_safe(&staged)?;
        if staged.exists() {
            return Err("旧版 Mod 删除暂存名称冲突".to_string());
        }
        entries.push(StagedModBackupDeletion {
            file_name,
            staged_name,
            sha1,
            file_identity: Some(file_identity),
        });
        held_files.push(file);
    }
    if entries.is_empty() {
        return Err(describe(0, errors.join("；")));
    }

    // 在第一次重命名前同步记录原名和内容身份，进程中断后也能还原。
    with_mod_update_rollback_store(&game_root, &safe_name, |store| {
        if store.instance_identity.as_ref() != Some(&directory) {
            return Err("实例目录已变化，请刷新实例列表后重试".to_string());
        }
        if store.active_backup_deletion.is_some() {
            return Err("旧版 Mod 删除尚未恢复".to_string());
        }
        store.active_backup_deletion = Some(entries.clone());
        Ok(())
    })?;

    let mut deleted_count = 0;
    let deleted = (|| -> Result<(), String> {
        for (entry, file) in entries.iter().zip(held_files) {
            require_instance_directory_token(&instance_dir, expected_instance_identity)?;
            let original = mods_dir.join(&entry.file_name);
            let staged = mods_dir.join(&entry.staged_name);
            move_opened_mod_to_vacant_path(&original, &file, &staged)
                .map_err(|error| format!("暂存旧版 Mod 失败: {}", error))?;
        }
        for entry in &entries {
            let staged = mods_dir.join(&entry.staged_name);
            require_old_mod_backup_token(&staged, entry.file_identity.as_deref().unwrap_or_default())?;
        }
        for entry in &entries {
            require_instance_directory_token(&instance_dir, expected_instance_identity)?;
            let staged = mods_dir.join(&entry.staged_name);
            // 在持有删除句柄时再次核对，外部同名文件不会因为摘要相同而被删除。
            let removed = remove_matching_regular_file(&staged, |identity, metadata| {
                let token = regular_snapshot_token(identity, metadata);
                if entry.file_identity.as_deref() != Some(token.as_str()) {
                    return Err("暂存的旧版 Mod 已变化，已保留文件".to_string());
                }
                require_file_sha1(&staged, &entry.sha1, "暂存的旧版 Mod")
            })?;
            if !removed {
                return Err("暂存的旧版 Mod 已移除，请刷新列表后重试".to_string());
            }
            deleted_count += 1;
        }
        Ok(())
    })();
    let recovered = require_instance_directory_token(&instance_dir, expected_instance_identity)
        .and_then(|_| recover_uncommitted_mod_update_transaction_in_file_task(
            &game_root, &safe_name, &mods_dir,
        ));
    if let Err(error) = deleted {
        errors.push(error);
    }
    if let Err(error) = recovered {
        errors.push(format!("恢复旧版 Mod 删除事务失败: {error}"));
    }
    if !errors.is_empty() {
        return Err(describe(deleted_count, errors.join("；")));
    }

    let backups = list_old_mod_backups_in_dir(&mods_dir)?;
    require_instance_directory_token(&instance_dir, expected_instance_identity)?;
    Ok(backups)
}

fn require_old_mod_backup_token(path: &Path, expected: &str) -> Result<(), String> {
    if regular_file_token(path)?.as_deref() != Some(expected) {
        return Err(format!(
            "旧版 Mod 文件已变化，请刷新列表后重试: {}",
            path.display()
        ));
    }
    Ok(())
}

fn require_open_backup_token(path: &Path, file: &std::fs::File, expected: &str) -> Result<(), String> {
    if opened_regular_file_token(path, file)? != expected {
        return Err(format!("旧版 Mod 文件已变化，请刷新列表后重试: {}", path.display()));
    }
    Ok(())
}

fn verify_staged_backup(
    path: &Path, file: &mut std::fs::File, entry: &StagedModBackupDeletion,
) -> Result<(), String> {
    if let Some(identity) = &entry.file_identity {
        require_open_backup_token(path, file, identity)?;
    }
    verify_recovery_mod(path, file, &entry.sha1, None, "旧版 Mod 备份")
}

fn recover_staged_backup_deletion(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    store: &mut ModUpdateRollbackStore,
) -> Result<bool, String> {
    let Some(entries) = store.active_backup_deletion.as_ref() else {
        return Ok(false);
    };
    let mut deleted = HashSet::new();
    for entry in entries {
        let original = safe_path_name(&entry.file_name, "旧版 Mod 备份名")?;
        let staged = safe_path_name(&entry.staged_name, "旧版 Mod 暂存名")?;
        let valid_staged = staged.strip_prefix(".oaoi-delete-").is_some_and(|suffix| {
            suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        if !is_old_mod_backup_name(&original)
            || !valid_staged
            || entry.sha1.len() != 40
            || !entry.sha1.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("旧版 Mod 删除日志格式无效".to_string());
        }
        let original_path = mods_dir.join(&original);
        let staged_path = mods_dir.join(staged);
        match (manual_rollback_path_exists(&original_path)?, manual_rollback_path_exists(&staged_path)?) {
            (false, false) => {
                deleted.insert(original);
            }
            (true, false) => {
                let mut file = crate::downloader::fs::open_stable_read(&original_path)?;
                verify_staged_backup(&original_path, &mut file, entry)?;
            }
            (false, true) => {
                let mut file = open_mod_to_rename(&staged_path)?;
                verify_staged_backup(&staged_path, &mut file, entry)?;
                move_opened_mod_to_vacant_path(&staged_path, &file, &original_path)
                    .map_err(|error| format!("恢复旧版 Mod 备份 {} 失败: {}", original, error))?;
            }
            _ => {
                return Err(format!(
                    "旧版 Mod 删除日志与文件不匹配，已保留现场: {}",
                    original
                ))
            }
        }
    }
    store
        .records
        .retain(|record| !deleted.contains(&record.old_backup_file_name));
    store.active_backup_deletion = None;
    save_mod_update_rollback_store_unlocked(game_root, safe_name, store)?;
    Ok(true)
}

pub(crate) fn recover_uncommitted_mod_update_transaction(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
) -> Result<bool, String> {
    recover_mod_update_transaction_for_read(game_root, safe_name, mods_dir, false)
        .map(|result| result.recovered)
}

pub(crate) struct ModReadRecovery {
    recovered: bool,
    pub(crate) source_warning: Option<String>,
}

enum RestoreSources {
    BestEffort,
    Required,
    Skip,
    Launch,
}

/// 调用方持有实例 Mod 锁。日志完整时才判断受恢复影响的导出目录。
pub(crate) fn pending_mod_export_directories(
    game_root: &Path,
    safe_name: &str,
) -> Result<HashSet<&'static str>, String> {
    let store_lock = mod_update_store_lock(game_root, safe_name)?;
    let _guard = store_lock
        .lock()
        .map_err(|_| "Mod 更新回档存储锁已损坏".to_string())?;
    for path in [
        staged_instance_mod_state_path(game_root, safe_name),
        legacy_staged_instance_mod_state_path(game_root, safe_name),
    ] {
        ensure_managed_path_safe(&path)?;
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Err("存在待恢复的实例删除记录".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("读取实例删除记录失败: {error}")),
        }
    }
    let path = readable_rollback_store_path(game_root, safe_name)?;
    let Some(store) = read_mod_update_rollback_file(&path)? else {
        return Ok(HashSet::new());
    };
    let mut affected = HashSet::new();
    if store.active_manual_rollback.is_some()
        || store.active_backup_deletion.is_some()
        || store.pending_restored_sources.is_some()
    {
        affected.insert("mods");
    }
    if let Some(transaction) = store.active_transaction {
        if !transaction.entries.is_empty() {
            affected.insert("mods");
        }
        for entry in transaction.created_files {
            affected.insert(match entry.sub_dir.as_str() {
                "mods" => "mods",
                "resourcepacks" => "resourcepacks",
                "shaderpacks" => "shaderpacks",
                _ => return Err("在线文件事务的下载目录无效".to_string()),
            });
        }
    }
    Ok(affected)
}

pub(crate) fn recover_mod_update_transaction_for_read(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    in_file_task: bool,
) -> Result<ModReadRecovery, String> {
    recover_uncommitted_mod_transaction(
        game_root,
        safe_name,
        mods_dir,
        None,
        in_file_task,
        RestoreSources::BestEffort,
    )
}

pub(crate) fn recover_uncommitted_mod_update_transaction_in_file_task(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
) -> Result<bool, String> {
    let recovered = recover_uncommitted_mod_transaction(
        game_root,
        safe_name,
        mods_dir,
        None,
        true,
        RestoreSources::Required,
    )?;
    #[cfg(windows)]
    clean_abandoned_mod_downloads(&version_dir(game_root, safe_name));
    Ok(recovered.recovered)
}

pub(crate) fn recover_mod_transactions_before_online_download(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
) -> Result<ModReadRecovery, String> {
    let recovered = recover_mod_update_transaction_for_read(game_root, safe_name, mods_dir, true)?;
    #[cfg(windows)]
    clean_abandoned_mod_downloads(&version_dir(game_root, safe_name));
    Ok(recovered)
}

pub(crate) fn recover_uncommitted_mod_update_transaction_before_launch(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
) -> Result<bool, String> {
    // 未完成的 Mod 文件事务仍须恢复，来源同步和旧备份清理留给 Mod 管理。
    let recovered = recover_uncommitted_mod_transaction(
        game_root,
        safe_name,
        mods_dir,
        None,
        true,
        RestoreSources::Launch,
    )?;
    #[cfg(windows)]
    clean_abandoned_mod_downloads(&version_dir(game_root, safe_name));
    Ok(recovered.recovered)
}

#[cfg(windows)]
fn clean_abandoned_mod_downloads(instance_dir: &Path) {
    fn managed_stage_file(path: &Path, base: &Path) -> bool {
        crate::downloader::fs::managed_paths(base)
            .iter()
            .any(|candidate| candidate == path)
    }

    fn owner_is_gone(entry: &std::fs::DirEntry, pid: &str) -> bool {
        let Some(pid) = pid.parse::<u32>().ok().filter(|pid| *pid != 0) else {
            return false;
        };
        let Ok(created) = entry.metadata().and_then(|metadata| metadata.created()) else {
            return false;
        };
        // 多个进程可共用游戏目录，无法确认存活状态时保留日志。
        crate::launch::install_marker_owner_running(pid, created).is_ok_and(|running| !running)
    }

    for sub_dir in ["mods", "resourcepacks", "shaderpacks"] {
        let directory = instance_dir.join(sub_dir);
        if ensure_managed_path_safe(&directory).is_err() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if ensure_managed_path_safe(&path).is_err() {
                continue;
            }
            if kind.is_file() {
                let Some(mark) = name.strip_prefix(".oaoi-online-") else {
                    continue;
                };
                let Some((id, _)) = mark.split_once(".part") else {
                    continue;
                };
                let Some((pid, nonce)) = id.split_once('-') else {
                    continue;
                };
                if nonce.parse::<u64>().is_ok()
                    && managed_stage_file(&path, &directory.join(format!(".oaoi-online-{id}.part")))
                    && owner_is_gone(&entry, pid)
                {
                    let _ = std::fs::remove_file(path);
                }
            } else if sub_dir == "mods" && kind.is_dir() {
                let Some(id) = name.strip_prefix(".oaoi-mod-update-") else {
                    continue;
                };
                let pid = match id.split_once('-') {
                    Some((pid, seq)) if seq.parse::<u32>().is_ok() => pid,
                    Some(_) => continue,
                    None => id,
                };
                if !owner_is_gone(&entry, pid) {
                    continue;
                }
                let Ok(files) = std::fs::read_dir(&path) else {
                    continue;
                };
                for file in files.flatten() {
                    let child = file.path();
                    let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    let Some((mod_name, _)) = name.rsplit_once(".download") else {
                        continue;
                    };
                    if is_mod_update_archive(mod_name, true)
                        && managed_stage_file(&child, &path.join(format!("{mod_name}.download")))
                        && file.file_type().is_ok_and(|kind| kind.is_file())
                        && ensure_managed_path_safe(&child).is_ok()
                    {
                        let _ = std::fs::remove_file(child);
                    }
                }
                // 用非递归删除保留任何不认识的目录或文件。
                let _ = std::fs::remove_dir(path);
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn begin_online_mod_transaction(
    game_root: &Path,
    safe_name: &str,
) -> Result<String, String> {
    begin_online_mod_transaction_on_instance(game_root, safe_name, None)
}

pub(crate) fn begin_online_mod_transaction_on_instance(
    game_root: &Path,
    safe_name: &str,
    expected_instance: Option<&InstanceDirectoryIdentity>,
) -> Result<String, String> {
    let transaction_id = format!("online-{}", new_mod_update_transaction_id());
    with_mod_update_rollback_store(game_root, safe_name, |store| {
        if expected_instance.is_some_and(|expected| store.instance_identity.as_ref() != Some(expected)) {
            return Err("在线下载的目标实例目录已变化".to_string());
        }
        if store.active_transaction.is_some() || store.active_manual_rollback.is_some() {
            return Err("检测到尚未恢复的 Mod 文件事务，请重新进入实例后再试".to_string());
        }
        store.active_transaction = Some(ModUpdateTransactionState {
            id: transaction_id.clone(),
            started_at_ms: now_ms(),
            entries: Vec::new(),
            created_files: Vec::new(),
        });
        Ok(transaction_id.clone())
    })
}

fn online_transaction_path_is_link(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn online_created_file_path(
    instance_dir: &Path,
    entry: &OnlineModCreatedFile,
) -> Result<PathBuf, String> {
    ensure_managed_path_safe(instance_dir)?;
    if !matches!(
        entry.sub_dir.as_str(),
        "mods" | "resourcepacks" | "shaderpacks"
    ) {
        return Err("在线文件事务的下载目录无效".to_string());
    }
    let file_name = safe_path_name(&entry.file_name, "文件名")?;
    let instance_dir = instance_dir
        .canonicalize()
        .map_err(|e| format!("读取实例目录失败: {}", e))?;
    let parent = instance_dir.join(&entry.sub_dir);
    // 固定目录只接受普通目录，拒绝链接与 Windows 重解析点；不依赖磁盘保存的大小写。
    match std::fs::symlink_metadata(&parent) {
        Ok(metadata) if metadata.is_dir() && !online_transaction_path_is_link(&metadata) => {}
        Ok(_) => return Err("在线文件事务目录已指向其他位置，已拒绝自动处理".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("读取在线文件事务目录失败: {}", error)),
    }
    let path = parent.join(file_name);
    ensure_managed_path_safe(&path)?;
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() || online_transaction_path_is_link(&metadata) => {
            return Err("在线文件事务目标不是普通文件，已拒绝自动处理".to_string());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("读取在线文件事务目标失败: {}", error)),
    }
    Ok(path)
}

pub(crate) fn prepare_online_file_creation_from_staging(
    game_root: &Path,
    safe_name: &str,
    transaction_id: &str,
    path: &Path,
    staged_path: &Path,
    sha1: &str,
) -> Result<InstanceDirectoryIdentity, String> {
    let file_identity = required_regular_file_identity(staged_path)?;
    track_online_file_creation(
        game_root,
        safe_name,
        transaction_id,
        path,
        sha1,
        Some(file_identity.clone()),
    )?;
    Ok(file_identity)
}

#[cfg(test)]
pub(crate) fn prepare_online_file_creation(
    game_root: &Path,
    safe_name: &str,
    transaction_id: &str,
    path: &Path,
    sha1: &str,
) -> Result<(), String> {
    track_online_file_creation(game_root, safe_name, transaction_id, path, sha1, None)
}

fn track_online_file_creation(
    game_root: &Path,
    safe_name: &str,
    transaction_id: &str,
    path: &Path,
    sha1: &str,
    file_identity: Option<InstanceDirectoryIdentity>,
) -> Result<(), String> {
    let instance_dir = version_dir(game_root, safe_name);
    let relative = path
        .strip_prefix(&instance_dir)
        .map_err(|_| "在线文件事务目标不属于当前实例".to_string())?;
    let parts = relative.components().collect::<Vec<_>>();
    if parts.len() != 2 {
        return Err("在线文件事务目标路径无效".to_string());
    }
    let entry = OnlineModCreatedFile {
        sub_dir: parts[0].as_os_str().to_string_lossy().into_owned(),
        file_name: parts[1].as_os_str().to_string_lossy().into_owned(),
        sha1: sha1.to_string(),
        file_identity,
    };
    if sha1.len() != 40 || !sha1.bytes().all(|value| value.is_ascii_hexdigit()) {
        return Err("在线文件事务缺少有效的内容身份".to_string());
    }
    let target = online_created_file_path(&instance_dir, &entry)?;
    if target.exists() {
        return Err("在线文件事务目标已存在，不能登记为新建文件".to_string());
    }
    with_mod_update_rollback_store(game_root, safe_name, |store| {
        let transaction = store
            .active_transaction
            .as_mut()
            .filter(|transaction| transaction.id == transaction_id)
            .ok_or_else(|| "在线 Mod 文件事务已失效".to_string())?;
        transaction.created_files.push(entry);
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn prepare_online_mod_replacement(
    game_root: &Path,
    safe_name: &str,
    transaction_id: &str,
    old_path: &Path,
    new_path: &Path,
    new_sha1: &str,
    keep_new_on_recovery: bool,
) -> Result<PathBuf, String> {
    let mut file = crate::downloader::fs::open_stable_read(old_path)?;
    let snapshot = mod_file_snapshot(old_path, &mut file, None)?;
    prepare_online_mod_replacement_from_snapshot(
        game_root, safe_name, transaction_id, old_path, new_path, new_sha1,
        keep_new_on_recovery, &snapshot,
    )
}

pub(crate) fn prepare_online_mod_replacement_from_snapshot(
    game_root: &Path,
    safe_name: &str,
    transaction_id: &str,
    old_path: &Path,
    new_path: &Path,
    new_sha1: &str,
    keep_new_on_recovery: bool,
    snapshot: &ModFileSnapshot,
) -> Result<PathBuf, String> {
    ensure_managed_path_safe(old_path)?;
    ensure_managed_path_safe(new_path)?;
    let old_file_name = old_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "旧版 Mod 文件名无效".to_string())?;
    let new_file_name = new_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "新版 Mod 文件名无效".to_string())?;
    let backup_path = next_old_mod_backup_path(old_path, old_file_name)?;
    let backup_file_name = backup_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "旧版 Mod 备份文件名无效".to_string())?;
    let old_sha1 = snapshot.sha1.clone();
    let old_source = load_update_cache(game_root, safe_name).and_then(|cache| {
        let by_base = index_cached_toggle_aliases(Some(&cache));
        let counts = local_toggle_alias_counts(old_path.parent()?);
        let file = cached_mod_file_by_name(&cache, &by_base, &counts, old_file_name)?;
        rollback_source_snapshot(&cache, file, &old_sha1)
    });
    let updated_at_ms = now_ms();
    let entry = ModUpdateTransactionEntry {
        record: ModUpdateRollbackRecord {
            id: mod_update_rollback_id(old_file_name, new_file_name, updated_at_ms),
            display_name: display_name_from_file(old_file_name),
            old_file_name: old_file_name.to_string(),
            old_backup_file_name: backup_file_name.to_string(),
            old_sha1: Some(old_sha1.clone()),
            old_source,
            new_file_name: new_file_name.to_string(),
            new_sha1: new_sha1.to_string(),
            updated_at_ms,
        },
        old_sha1,
        old_file_identity: Some(snapshot.identity.clone()),
        keep_new_on_recovery,
        new_file_identity: None,
    };
    with_mod_update_rollback_store(game_root, safe_name, |store| {
        let transaction = store
            .active_transaction
            .as_mut()
            .filter(|transaction| transaction.id == transaction_id)
            .ok_or_else(|| "在线 Mod 文件事务已失效".to_string())?;
        transaction.entries.push(entry);
        Ok(backup_path.clone())
    })
}

pub(crate) fn commit_online_mod_transaction(
    game_root: &Path,
    safe_name: &str,
    transaction_id: &str,
) -> Result<Option<String>, String> {
    let mods_dir = version_dir(game_root, safe_name).join("mods");
    ensure_mod_update_paths_safe(game_root, safe_name, &mods_dir)?;
    let store_lock = mod_update_store_lock(game_root, safe_name)?;
    let _store_guard = store_lock
        .lock()
        .map_err(|_| "Mod 更新回档存储锁已损坏".to_string())?;
    let mut store = load_mod_update_rollback_store_unlocked(game_root, safe_name)?;
    let transaction = match store.active_transaction.as_ref() {
        Some(transaction) if transaction.id == transaction_id => transaction.clone(),
        Some(_) => return Err("在线 Mod 文件事务已被其他事务替换".to_string()),
        None => return Err("在线 Mod 文件事务不存在".to_string()),
    };
    // 先把备份登记为可追踪回档，再清理文件；中途退出也不会留下无主备份。
    merge_mod_update_rollback_records(
        &mut store,
        transaction
            .entries
            .iter()
            .map(|entry| entry.record.clone())
            .collect(),
    );
    store.active_transaction = None;
    save_mod_update_rollback_store_unlocked(game_root, safe_name, &store)?;

    let mut cleaned_record_ids = HashSet::new();
    let mut warnings = Vec::new();
    for entry in &transaction.entries {
        match cleanup_committed_online_mod_backup(&mods_dir, entry) {
            Ok(()) => {
                cleaned_record_ids.insert(entry.record.id.clone());
            }
            Err(error) => warnings.push(format!(
                "清理旧版备份失败，已保留回档记录 {}: {error}",
                entry.record.old_backup_file_name,
            )),
        }
    }
    if !cleaned_record_ids.is_empty() {
        store
            .records
            .retain(|record| !cleaned_record_ids.contains(&record.id));
        if let Err(error) = save_mod_update_rollback_store_unlocked(game_root, safe_name, &store) {
            warnings.push(format!("清理在线事务回档记录失败: {error}"));
        }
    }
    // 提交记录已经落盘。后续清理不可把下载结果改回失败或触发回滚。
    Ok((!warnings.is_empty()).then(|| warnings.join("\n")))
}

fn cleanup_committed_online_mod_backup(
    mods_dir: &Path,
    entry: &ModUpdateTransactionEntry,
) -> Result<(), String> {
    let file_name = safe_path_name(&entry.record.old_backup_file_name, "文件名")?;
    if !is_old_mod_backup_name(&file_name) {
        return Err("旧版备份文件名无效".to_string());
    }
    let path = mods_dir.join(file_name);
    remove_matching_regular_file(&path, |identity, _| {
        if entry
            .old_file_identity
            .as_ref()
            .is_some_and(|expected| expected != identity)
        {
            return Err("备份已被其他文件替换".to_string());
        }
        require_file_sha1(&path, &entry.old_sha1, "旧版备份")
    })?;
    Ok(())
}

pub(crate) fn rollback_online_mod_transaction(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    transaction_id: &str,
) -> Result<(), String> {
    recover_uncommitted_mod_transaction(
        game_root,
        safe_name,
        mods_dir,
        Some(transaction_id),
        true,
        RestoreSources::Skip,
    )
    .map(|_| ())
}

fn recover_uncommitted_mod_transaction(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    expected_transaction_id: Option<&str>,
    in_file_task: bool,
    restore_sources: RestoreSources,
) -> Result<ModReadRecovery, String> {
    let for_launch = matches!(restore_sources, RestoreSources::Launch);
    if for_launch {
        ensure_mod_rollback_paths_safe(game_root, safe_name, mods_dir)?;
    } else {
        ensure_mod_update_paths_safe(game_root, safe_name, mods_dir)?;
    }
    let store_lock = mod_update_store_lock(game_root, safe_name)?;
    let _store_guard = store_lock
        .lock()
        .map_err(|_| "Mod 更新回档存储锁已损坏".to_string())?;
    // 纯读取不执行恢复，存在恢复副本或事务时再登记写盘活动。
    let recovered_instance = staged_instance_mod_state_path(game_root, safe_name).exists()
        || legacy_staged_instance_mod_state_path(game_root, safe_name).exists();
    let mut recovery_task = if recovered_instance && !in_file_task {
        Some(crate::instance::begin_file_task()?)
    } else {
        None
    };
    if recovered_instance {
        restore_staged_instance_mod_state_unlocked(game_root, safe_name)?;
    }
    let mut store = read_bound_mod_update_rollback_store(game_root, safe_name, for_launch)?;
    let recovered_manual = store.active_manual_rollback.is_some();
    if !in_file_task
        && recovery_task.is_none()
        && (recovered_manual
            || store.active_transaction.is_some()
            || (!for_launch && store.active_backup_deletion.is_some()))
    {
        recovery_task = Some(crate::instance::begin_file_task()?);
    }
    let recovered_backups = !for_launch
        && recover_staged_backup_deletion(game_root, safe_name, mods_dir, &mut store)?;
    if recovered_manual {
        recover_manual_rollback_moves(game_root, safe_name, mods_dir, &mut store, 0)?;
    }
    let recovered_transaction = store.active_transaction.is_some();
    if let Some(transaction) = store.active_transaction.clone() {
        if expected_transaction_id.is_some_and(|expected| transaction.id != expected) {
            return Err("在线 Mod 文件事务与当前持久化事务不一致".to_string());
        }
        recover_active_mod_update_transaction(
            game_root,
            safe_name,
            mods_dir,
            &mut store,
            transaction,
        )?;
    }
    let mut result = ModReadRecovery {
        recovered: recovered_instance
            || recovered_manual
            || recovered_backups
            || recovered_transaction,
        source_warning: (!store.pending_verification.is_empty()).then(|| {
            "部分旧回档记录的实例归属待核验，已保留原记录和备份".to_string()
        }),
    };
    if store.pending_restored_sources.is_some()
        && !matches!(restore_sources, RestoreSources::Skip | RestoreSources::Launch)
    {
        let sync = (|| {
            let _task = if !in_file_task && recovery_task.is_none() {
                Some(crate::instance::begin_file_task()?)
            } else {
                None
            };
            sync_restored_mod_sources(game_root, safe_name, mods_dir, &mut store)
        })();
        match sync {
            Ok(()) => result.recovered = true,
            Err(error) if matches!(restore_sources, RestoreSources::BestEffort) => {
                eprintln!(
                    "[mod-update] 实例 {} 回档来源缓存待同步: {}",
                    safe_name, error
                );
                let message = "回档已完成，Mod 来源缓存将在下次读取时重试";
                result.source_warning = Some(match result.source_warning {
                    Some(warning) => format!("{warning}；{message}"),
                    None => message.to_string(),
                });
            }
            Err(error) => return Err(error),
        }
    }
    Ok(result)
}

fn recover_active_mod_update_transaction(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    store: &mut ModUpdateRollbackStore,
    mut transaction: ModUpdateTransactionState,
) -> Result<(), String> {
    // 先撤销新建文件并逐条落盘，再还原旧版，避免重试时误删旧版。
    while let Some(entry) = transaction.created_files.last() {
        let path = online_created_file_path(&version_dir(game_root, safe_name), entry)?;
        remove_transaction_new_file(&path, &entry.sha1, entry.file_identity.as_ref()).map_err(|error| {
            format!(
                "未提交的在线文件事务 {} 自动恢复失败: {}: {}",
                transaction.id, entry.file_name, error
            )
        })?;
        transaction.created_files.pop();
        store.active_transaction = Some(transaction.clone());
        save_mod_update_rollback_store_unlocked(game_root, safe_name, store)?;
    }

    // 共用目标的条目按逆序恢复，日志保留到全部成功。
    for entry in transaction.entries.iter().rev() {
        recover_mod_update_transaction_entry(mods_dir, entry, &transaction.entries).map_err(
            |error| {
                format!(
                    "未提交的 Mod 更新事务 {} 自动恢复失败: {}: {}",
                    transaction.id, entry.record.old_file_name, error
                )
            },
        )?;
    }

    let record_ids = transaction
        .entries
        .iter()
        .map(|entry| entry.record.id.as_str())
        .collect::<HashSet<_>>();
    store
        .records
        .retain(|record| !record_ids.contains(record.id.as_str()));
    store.active_transaction = None;
    save_mod_update_rollback_store_unlocked(game_root, safe_name, store)?;
    eprintln!(
        "[mod-update] 已自动恢复未提交事务: instance={} transaction={} files={}",
        safe_name,
        transaction.id,
        transaction.entries.len()
    );
    Ok(())
}

fn recover_mod_update_transaction_entry(
    mods_dir: &Path,
    entry: &ModUpdateTransactionEntry,
    transaction_entries: &[ModUpdateTransactionEntry],
) -> Result<(), String> {
    let old_file_name = safe_path_name(&entry.record.old_file_name, "文件名")?;
    let backup_file_name = safe_path_name(&entry.record.old_backup_file_name, "文件名")?;
    let new_file_name = safe_path_name(&entry.record.new_file_name, "文件名")?;
    if !is_old_mod_backup_name(&backup_file_name) {
        return Err("旧版备份文件名无效".to_string());
    }

    let old_path = mods_dir.join(old_file_name);
    let backup_path = mods_dir.join(backup_file_name);
    let new_path = mods_dir.join(new_file_name);
    for path in [&old_path, &backup_path, &new_path] {
        ensure_managed_path_safe(path)?;
    }
    if backup_path.is_file() {
        // 校验和恢复使用同一个打开的文件。旧版日志缺少文件身份时仍严格校验摘要。
        let mut backup = open_mod_to_rename(&backup_path)?;
        verify_recovery_mod(
            &backup_path, &mut backup, &entry.old_sha1, entry.old_file_identity.as_ref(), "旧版备份",
        )?;
        if !entry.keep_new_on_recovery {
            remove_uncommitted_mod_replacement(
                mods_dir,
                &new_path,
                &entry.record.new_sha1,
                entry.new_file_identity.as_ref(),
                transaction_entries,
            )?;
        }
        if old_path.exists() {
            return Err("旧版恢复目标已被其他文件占用".to_string());
        }
        move_opened_mod_to_vacant_path(&backup_path, &backup, &old_path)
            .map_err(|e| format!("恢复旧版 Mod 失败: {}", e))?;
        return Ok(());
    }

    let mut old = crate::downloader::fs::open_stable_read(&old_path)?;
    verify_recovery_mod(
        &old_path, &mut old, &entry.old_sha1, entry.old_file_identity.as_ref(), "旧版 Mod",
    )?;
    if !entry.keep_new_on_recovery && old_path != new_path && new_path.exists() {
        remove_uncommitted_mod_replacement(
            mods_dir,
            &new_path,
            &entry.record.new_sha1,
            entry.new_file_identity.as_ref(),
            transaction_entries,
        )?;
    }
    Ok(())
}

fn remove_uncommitted_mod_replacement(
    mods_dir: &Path,
    new_path: &Path,
    new_sha1: &str,
    new_file_identity: Option<&InstanceDirectoryIdentity>,
    transaction_entries: &[ModUpdateTransactionEntry],
) -> Result<(), String> {
    match std::fs::symlink_metadata(new_path) {
        Ok(metadata) if metadata.is_file() && !online_transaction_path_is_link(&metadata) => {}
        Ok(_) => return Err("新版 Mod 路径不是普通文件，已拒绝自动处理".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("读取新版 Mod 状态失败: {}", error)),
    }
    let canonical_new_path = new_path
        .canonicalize()
        .map_err(|error| format!("解析新版 Mod 路径失败: {}", error))?;
    for previous in transaction_entries {
        let old_file_name = safe_path_name(&previous.record.old_file_name, "文件名")?;
        let old_path = mods_dir.join(old_file_name);
        match std::fs::symlink_metadata(&old_path) {
            Ok(metadata) if metadata.is_file() && !online_transaction_path_is_link(&metadata) => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("读取旧版 Mod 状态失败: {}", error)),
        }
        // 比较真实路径以兼容 Windows 大小写别名，也不混淆大小写敏感目录中的不同文件。
        if old_path
            .canonicalize()
            .map_err(|error| format!("解析旧版 Mod 路径失败: {}", error))?
            != canonical_new_path
        {
            continue;
        }
        let backup_file_name = safe_path_name(&previous.record.old_backup_file_name, "文件名")?;
        if !is_old_mod_backup_name(&backup_file_name) {
            return Err("旧版备份文件名无效".to_string());
        }
        match std::fs::symlink_metadata(mods_dir.join(backup_file_name)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => continue,
            Err(error) => return Err(format!("读取旧版备份状态失败: {}", error)),
        }
        // 旧日志可能已恢复共享目标：备份消失且旧哈希吻合时，优先保护它，即使新旧哈希相同。
        if crate::downloader::fs::open_stable_read(new_path).is_ok_and(|mut file| {
            verify_recovery_mod(
                new_path, &mut file, &previous.old_sha1, previous.old_file_identity.as_ref(), "已恢复的旧版 Mod",
            ).is_ok()
        }) {
            return Ok(());
        }
    }
    remove_transaction_new_file(new_path, new_sha1, new_file_identity)
}

pub(crate) fn remove_transaction_new_file(
    path: &Path,
    expected_sha1: &str,
    expected_identity: Option<&InstanceDirectoryIdentity>,
) -> Result<(), String> {
    // 持有删除句柄后同时核对身份和摘要，外部替换或原地编辑均保留现场。
    remove_matching_regular_file(path, |identity, _| {
        if expected_identity.is_some_and(|expected| expected != identity) {
            return Err(format!("事务目标已被其他文件占用，现场已保留: {}", path.display()));
        }
        require_file_sha1(path, expected_sha1, "新版 Mod")
    })?;
    Ok(())
}

pub(crate) fn remove_owned_regular_file(
    path: &Path,
    expected: &InstanceDirectoryIdentity,
) -> Result<(), String> {
    remove_matching_regular_file(path, |identity, _| {
        if identity != expected {
            return Err(format!("事务目标已被其他文件占用，现场已保留: {}", path.display()));
        }
        Ok(())
    })?;
    Ok(())
}

pub(crate) fn remove_regular_file_with_token(path: &Path, expected: &str) -> Result<(), String> {
    let removed = remove_matching_regular_file(path, |identity, metadata| {
        if regular_snapshot_token(identity, metadata) != expected {
            return Err("Mod 文件已变化，请刷新列表后重试".to_string());
        }
        Ok(())
    })?;
    if !removed {
        return Err("Mod 文件已移除，请刷新列表后重试".to_string());
    }
    Ok(())
}

#[cfg(windows)]
fn remove_matching_regular_file(
    path: &Path,
    check: impl FnOnce(&InstanceDirectoryIdentity, &std::fs::Metadata) -> Result<(), String>,
) -> Result<bool, String> {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    ensure_managed_path_safe(path)?;
    let file = match std::fs::OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("无法独占待删除文件 {}: {error}", path.display())),
    };
    let metadata = file.metadata().map_err(|error| format!("读取待删除文件失败: {error}"))?;
    check_identity_metadata(path, &metadata, false)?;
    let identity = windows_identity_of_handle(&file, &metadata)?;
    check(&identity, &metadata)?;
    mark_open_regular_file_for_deletion(&file)?;
    Ok(true)
}

#[cfg(windows)]
pub(crate) fn mark_open_regular_file_for_deletion(file: &std::fs::File) -> Result<(), String> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileInformationByHandle(
            file: RawHandle,
            class: i32,
            info: *const std::ffi::c_void,
            bytes: u32,
        ) -> i32;
    }
    const FILE_DISPOSITION_INFO: i32 = 4;
    let delete = true;
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO,
            (&delete as *const bool).cast(),
            std::mem::size_of::<bool>() as u32,
        )
    };
    if ok == 0 {
        return Err(format!("移除事务文件失败: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(windows))]
fn remove_matching_regular_file(
    path: &Path,
    check: impl FnOnce(&InstanceDirectoryIdentity, &std::fs::Metadata) -> Result<(), String>,
) -> Result<bool, String> {
    let Some((identity, metadata)) = file_system_snapshot(path, false)? else {
        return Ok(false);
    };
    check(&identity, &metadata)?;
    std::fs::remove_file(path).map_err(|error| format!("移除事务文件失败: {error}"))?;
    Ok(true)
}

fn verify_recovery_mod(
    path: &Path,
    file: &mut std::fs::File,
    expected_sha1: &str,
    expected_identity: Option<&InstanceDirectoryIdentity>,
    label: &str,
) -> Result<(), String> {
    if expected_sha1.is_empty() {
        return Err(format!("{}缺少内容身份，已拒绝自动处理", label));
    }
    let actual = mod_file_snapshot(path, file, None)?;
    if expected_identity.is_some_and(|identity| identity != &actual.identity)
        || !actual.sha1.eq_ignore_ascii_case(expected_sha1)
    {
        return Err(format!("{}已发生变化，已保留文件: {}", label, path.display()));
    }
    Ok(())
}

fn require_file_sha1(path: &Path, expected_sha1: &str, label: &str) -> Result<(), String> {
    ensure_managed_path_safe(path)?;
    if expected_sha1.is_empty() {
        return Err(format!("{}缺少内容身份，已拒绝自动处理", label));
    }
    if !path.is_file() {
        return Err(format!("{}不存在", label));
    }
    let actual_sha1 = crate::downloader::fs::hash_file_sha1(path)?;
    if actual_sha1.eq_ignore_ascii_case(expected_sha1) {
        Ok(())
    } else {
        Err(format!("{}内容已变化，已拒绝自动处理", label))
    }
}

fn list_mod_update_rollbacks_blocking(
    game_dir: &str,
    name: &str,
    expected_instance_identity: &str,
) -> Result<Vec<ModUpdateRollbackRecord>, String> {
    let mutation_lock = checked_mod_update_lock(game_dir, name)?;
    let _mutation_guard = try_mod_maintenance_lock(&mutation_lock)?;
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let instance_dir = version_dir(&game_root, &safe_name);
    require_published_instance_token(&instance_dir, expected_instance_identity)?;
    let mods_dir = instance_dir.join("mods");
    recover_uncommitted_mod_update_transaction(&game_root, &safe_name, &mods_dir)?;
    let records = list_mod_update_rollbacks_for_paths(&game_root, &safe_name, &mods_dir)?;
    require_instance_directory_token(&instance_dir, expected_instance_identity)?;
    Ok(records)
}

fn list_mod_update_rollbacks_for_paths(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
) -> Result<Vec<ModUpdateRollbackRecord>, String> {
    ensure_mod_update_paths_safe(game_root, safe_name, mods_dir)?;
    let mut store = load_mod_update_rollback_store(game_root, safe_name)?;
    if store.records.is_empty() && !store.pending_verification.is_empty() {
        return Err(format!(
            "旧回档记录的实例归属待核验，已保留于 {}",
            readable_rollback_store_path(game_root, safe_name)?.display()
        ));
    }
    store.records.retain(|record| {
        is_old_mod_backup_name(&record.old_backup_file_name)
            && mods_dir.join(&record.old_backup_file_name).is_file()
    });
    Ok(store.records)
}

fn rollback_mod_updates_blocking(
    game_dir: &str,
    name: &str,
    expected_instance_identity: &str,
    record_ids: Vec<String>,
    java_path: Option<&str>,
) -> Result<ModBulkRollbackResult, String> {
    let java = crate::mod_analyzer::probe_mod_java_runtime(game_dir, java_path);
    let mutation_lock = checked_mod_update_lock(game_dir, name)?;
    let _mutation_guard = try_mod_maintenance_lock(&mutation_lock)?;
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let instance_dir = version_dir(&game_root, &safe_name);
    let directory = require_published_instance_token(&instance_dir, expected_instance_identity)?;
    let _instance_guard = hold_instance_directory(&instance_dir, expected_instance_identity)?;
    crate::mod_manager::ensure_instance_not_running(game_dir, &safe_name)?;
    let mods_dir = instance_dir.join("mods");
    ensure_mod_update_paths_safe(&game_root, &safe_name, &mods_dir)?;
    let _file_task = crate::instance::begin_file_task()?;
    std::fs::create_dir_all(&mods_dir).map_err(|e| e.to_string())?;
    recover_uncommitted_mod_update_transaction_in_file_task(&game_root, &safe_name, &mods_dir)?;

    let selected: HashSet<String> = record_ids.into_iter().collect();
    let store_lock = mod_update_store_lock(&game_root, &safe_name)?;
    let _store_guard = store_lock
        .lock()
        .map_err(|_| "Mod 更新回档存储锁已损坏".to_string())?;
    let mut store = load_mod_update_rollback_store_unlocked(&game_root, &safe_name)?;
    if store.instance_identity.as_ref() != Some(&directory) {
        return Err("实例目录已变化，请刷新实例列表后重试".to_string());
    }
    let original_records = store.records.clone();
    let mut kept = Vec::new();
    let mut failed = Vec::new();
    let mut seen_selected = HashSet::new();
    let mut succeeded = Vec::new();
    let mut restored_sources = Vec::new();
    // 提交前磁盘始终保留原始回档记录，文件移动日志负责撤销整个未提交批次。
    for record in &original_records {
        if !selected.is_empty() && !selected.contains(&record.id) {
            kept.push(record.clone());
            continue;
        }
        seen_selected.insert(record.id.clone());
        let checkpoint = manual_rollback_move_count(&store);
        let result = prepare_mod_rollback(&mods_dir, record).and_then(|prepared| {
            for entry in &prepared.moves {
                apply_manual_rollback_move(&game_root, &safe_name, &mods_dir, &mut store, entry)?;
            }
            Ok(prepared.restore_path)
        });
        match result {
            Ok(restored) => {
                let file_name = restored
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| record.old_file_name.clone());
                if let Some(mut source) = record.old_source.clone().filter(|source| {
                    record
                        .old_sha1
                        .as_deref()
                        .zip(source.file.sha1.as_deref())
                        .is_some_and(|(expected, stored)| expected.eq_ignore_ascii_case(stored))
                }) {
                    source.file.file_name = file_name.clone();
                    source.file.rel = format!("mods/{file_name}");
                    restored_sources.push(source);
                }
                succeeded.push(ModRollbackSuccess {
                    id: record.id.clone(),
                    display_name: record.display_name.clone(),
                    old_file_name: file_name,
                });
            }
            Err(error) => {
                if let Err(recovery_error) = recover_manual_rollback_moves(
                    &game_root, &safe_name, &mods_dir, &mut store, checkpoint,
                ) {
                    return Err(format!(
                        "回档失败: {}; 自动撤销失败，已保留恢复日志: {}",
                        error, recovery_error
                    ));
                }
                failed.push(ModRollbackFailure {
                    id: record.id.clone(),
                    display_name: record.display_name.clone(),
                    error,
                });
                kept.push(record.clone());
            }
        }
    }
    for missing_id in selected.difference(&seen_selected) {
        failed.push(ModRollbackFailure {
            id: missing_id.clone(),
            display_name: missing_id.clone(),
            error: "回档记录不存在".to_string(),
        });
    }
    kept.retain(|record| {
        is_old_mod_backup_name(&record.old_backup_file_name)
            && mods_dir.join(&record.old_backup_file_name).is_file()
    });
    let journal = store.active_manual_rollback.clone();
    let pinned_files = if let Some(journal) = &journal {
        match validate_manual_rollback_dependencies(&game_root, &safe_name, &mods_dir, journal, &java) {
            Ok(files) => files,
            Err(error) => {
                return Err(match recover_manual_rollback_moves(
                    &game_root, &safe_name, &mods_dir, &mut store, 0,
                ) {
                    Ok(()) => format!("回档校验失败，已恢复原文件: {}", error),
                    Err(recovery_error) => format!(
                        "回档校验失败: {}; 恢复原文件失败，已保留日志: {}",
                        error, recovery_error,
                    ),
                });
            }
        }
    } else {
        Vec::new()
    };
    let previous_plans = (!succeeded.is_empty()).then(|| {
        // 回档结算与来源待同步状态一并落盘，缓存失败可在下次操作重试。
        store.pending_restored_sources = Some(PendingRestoredModSources {
            directory,
            sources: restored_sources,
        });
        (
            std::mem::take(&mut store.update_plans),
            std::mem::take(&mut store.plan_generation),
        )
    });
    store.records = kept;
    store.active_manual_rollback = None;
    if let Err(error) = save_mod_update_rollback_store_unlocked(&game_root, &safe_name, &store) {
        drop(pinned_files);
        if let Some((plans, generation)) = previous_plans {
            store.update_plans = plans;
            store.plan_generation = generation;
            store.pending_restored_sources = None;
        }
        store.records = original_records;
        store.active_manual_rollback = journal;
        return Err(
            match recover_manual_rollback_moves(&game_root, &safe_name, &mods_dir, &mut store, 0) {
                Ok(()) => format!("保存回档记录失败，已撤销文件回档: {}", error),
                Err(recovery_error) => format!(
                    "保存回档记录失败: {}; 文件撤销失败，已保留恢复日志: {}",
                    error, recovery_error
                ),
            },
        );
    }
    drop(pinned_files);
    let cache_warning = sync_restored_mod_sources(&game_root, &safe_name, &mods_dir, &mut store)
        .err()
        .map(|error| {
            eprintln!(
                "[mod-update] 实例 {} 回档来源缓存待同步: {}",
                safe_name, error
            );
            "回档已完成，Mod 来源缓存将在下次读取时重试".to_string()
        });
    Ok(ModBulkRollbackResult {
        remaining_records: store.records,
        succeeded,
        failed,
        cache_warning,
    })
}

fn rollback_source_snapshot(
    cache: &ModUpdateCache,
    file: &CachedModFile,
    sha1: &str,
) -> Option<RollbackCachedModSource> {
    if !file
        .sha1
        .as_deref()
        .is_some_and(|cached| cached.eq_ignore_ascii_case(sha1))
        || detected_sources_from_cache(file)
            .resolved_project()
            .is_none()
    {
        return None;
    }
    Some(RollbackCachedModSource {
        mc_version: cache.mc_version.clone(),
        loader: cache.loader.clone(),
        file: file.clone(),
    })
}

fn sync_restored_mod_sources(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    store: &mut ModUpdateRollbackStore,
) -> Result<(), String> {
    let Some(pending) = store.pending_restored_sources.as_ref() else {
        return Ok(());
    };
    if instance_directory_identity(&version_dir(game_root, safe_name))?.as_ref()
        == Some(&pending.directory)
    {
        ensure_managed_path_safe(&update_cache_path(game_root, safe_name))?;
        let mut cache = load_update_cache(game_root, safe_name);
        merge_restored_mod_sources(safe_name, mods_dir, pending, &mut cache)?;
        if let Some(mut cache) = cache {
            invalidate_mod_update_results_after_rollback(&mut cache);
            save_update_cache(game_root, safe_name, &cache)
                .map_err(|error| format!("保存回档后的 Mod 来源失败: {error}"))?;
        }
    }
    store.pending_restored_sources = None;
    save_mod_update_rollback_store_unlocked(game_root, safe_name, store)
}

fn invalidate_mod_update_results_after_rollback(cache: &mut ModUpdateCache) {
    cache.version = UPDATE_CACHE_VERSION;
    cache.checked_at = 0;
    cache.updates.clear();
    cache.links.clear();
    cache.plan_generation.clear();
}

fn merge_restored_mod_sources(
    safe_name: &str,
    mods_dir: &Path,
    pending: &PendingRestoredModSources,
    cache: &mut Option<ModUpdateCache>,
) -> Result<(), String> {
    if pending.sources.is_empty() {
        return Ok(());
    }
    let local_base_counts = local_toggle_alias_counts(mods_dir);
    for source in &pending.sources {
        let file_name = safe_path_name(&source.file.file_name, "回档 Mod 文件名")?;
        let path = mods_dir.join(&file_name);
        let actual_sha1 = manual_rollback_file_hash(&path)?;
        if !actual_sha1
            .as_deref()
            .zip(source.file.sha1.as_deref())
            .is_some_and(|(actual, expected)| actual.eq_ignore_ascii_case(expected))
        {
            continue;
        }
        let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
        let mut entry = source.file.clone();
        entry.rel = format!("mods/{file_name}");
        entry.size = metadata.len();
        entry.modified_ms = metadata
            .modified()
            .ok()
            .map(system_time_ms)
            .unwrap_or_default();
        let cache = cache.get_or_insert_with(|| ModUpdateCache {
            version: UPDATE_CACHE_VERSION,
            name: safe_name.to_string(),
            mc_version: source.mc_version.clone(),
            loader: source.loader.clone(),
            ..ModUpdateCache::default()
        });
        let base = toggle_base(&file_name);
        if local_base_counts.get(base) == Some(&1) {
            cache
                .files
                .retain(|_, file| toggle_base(&file.file_name) != base);
        }
        cache.files.insert(file_name, entry);
    }
    Ok(())
}

fn overlay_pending_restored_mod_sources(
    game_root: &Path,
    safe_name: &str,
    cache: &mut Option<ModUpdateCache>,
) -> Result<(), String> {
    let store = load_mod_update_rollback_store(game_root, safe_name)?;
    let Some(pending) = store.pending_restored_sources else {
        return Ok(());
    };
    let instance_dir = version_dir(game_root, safe_name);
    if instance_directory_identity(&instance_dir)?.as_ref() == Some(&pending.directory) {
        if let Some(cache) = cache.as_mut() {
            invalidate_mod_update_results_after_rollback(cache);
        }
        merge_restored_mod_sources(safe_name, &instance_dir.join("mods"), &pending, cache)?;
    }
    Ok(())
}

fn load_update_cache_for_read(game_root: &Path, safe_name: &str) -> Option<ModUpdateCache> {
    let mut cache = load_update_cache(game_root, safe_name);
    if let Err(error) = overlay_pending_restored_mod_sources(game_root, safe_name, &mut cache) {
        eprintln!(
            "[mod-update] 读取待同步回档来源失败 {}: {}",
            safe_name, error
        );
    }
    cache
}

pub(crate) fn load_export_mod_files(
    game_root: &Path,
    safe_name: &str,
) -> impl Iterator<Item = CachedModFile> {
    // 导出共用缓存迁移和待同步回档来源，防止信任旧版指纹猜测。
    load_update_cache_for_read(game_root, safe_name)
        .map(|cache| cache.files)
        .unwrap_or_default()
        .into_values()
}

fn validate_manual_rollback_dependencies(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    journal: &ManualModRollbackTransaction,
    java: &crate::mod_analyzer::ModJavaRuntime,
) -> Result<Vec<std::fs::File>, String> {
    // 同批回档可以经过多次改名，用最终位置找回每个文件在本次事务前的位置。
    let mut files = HashMap::new();
    for entry in &journal.moves {
        let (from, to) = manual_rollback_move_paths(mods_dir, entry)?;
        let original = files
            .remove(&destination_key(&from))
            .map(|(original, _, _)| original)
            .unwrap_or(from);
        files.insert(destination_key(&to), (original, to, entry));
    }
    let mut pinned = Vec::with_capacity(files.len());
    let mut replaced = Vec::with_capacity(files.len());
    for (from, to, entry) in files.into_values() {
        let mut file = crate::downloader::fs::open_stable_read(&to)?;
        verify_recovery_mod(&to, &mut file, &entry.sha1, entry.file_identity.as_ref(), "回档结果")?;
        pinned.push(file);
        replaced.push((from, to));
    }
    let instance_dir = version_dir(game_root, safe_name);
    let config_path = crate::instance::version_json_path(&instance_dir, safe_name);
    // 没有版本配置的残留目录仍可恢复文件，其文件内容仍按移动日志完整核验。
    if !manual_rollback_path_exists(&config_path)? {
        return Ok(pinned);
    }
    let (runtime, sources) = crate::instance::load_mod_runtime_snapshot(game_root, safe_name)?;
    pinned.extend(crate::fabric_upgrade::lock_current_version_sources(&sources)?);
    let (loader, _) = crate::instance::detect_loader(&runtime.json, safe_name);
    let mc_version = crate::instance::infer_mc_version(&runtime.json);
    let created = replaced
        .iter()
        .map(|(_, to)| to.clone())
        .collect::<Vec<_>>();
    crate::mod_analyzer::validate_mod_rollback_dependencies(
        game_root, safe_name, &loader, &mc_version, &created, &replaced, java,
    )?;
    Ok(pinned)
}

fn manual_rollback_move_count(store: &ModUpdateRollbackStore) -> usize {
    store
        .active_manual_rollback
        .as_ref()
        .map_or(0, |journal| journal.moves.len())
}

fn manual_rollback_move_paths(
    mods_dir: &Path,
    entry: &ManualModRollbackMove,
) -> Result<(PathBuf, PathBuf), String> {
    let from = mods_dir.join(safe_path_name(&entry.from_file_name, "回档源文件名")?);
    let to = mods_dir.join(safe_path_name(&entry.to_file_name, "回档目标文件名")?);
    crate::downloader::fs::ensure_managed_path_safe(&from)?;
    crate::downloader::fs::ensure_managed_path_safe(&to)?;
    if same_mod_path(&from, &to)
        || entry.sha1.len() != 40
        || !entry.sha1.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("回档移动日志的路径或文件身份无效".to_string());
    }
    Ok((from, to))
}

fn manual_rollback_path_exists(path: &Path) -> Result<bool, String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(format!("回档路径不是普通文件: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("读取回档文件失败 {}: {}", path.display(), error)),
    }
}

fn manual_rollback_file_hash(path: &Path) -> Result<Option<String>, String> {
    if !manual_rollback_path_exists(path)? {
        return Ok(None);
    }
    let mut file = crate::downloader::fs::open_stable_read(path)?;
    crate::downloader::fs::hash_reader_sha1(&mut file, None).map(Some)
}

fn validate_manual_rollback_move(
    mods_dir: &Path,
    entry: &ManualModRollbackMove,
) -> Result<(PathBuf, PathBuf, std::fs::File), String> {
    let (from, to) = manual_rollback_move_paths(mods_dir, entry)?;
    let mut file = open_mod_to_rename(&from)?;
    verify_recovery_mod(&from, &mut file, &entry.sha1, entry.file_identity.as_ref(), "回档源文件")?;
    if manual_rollback_path_exists(&to)? {
        return Err(format!("回档目标已存在，拒绝覆盖: {}", to.display()));
    }
    Ok((from, to, file))
}

fn apply_manual_rollback_move(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    store: &mut ModUpdateRollbackStore,
    entry: &ManualModRollbackMove,
) -> Result<(), String> {
    let (from, to, file) = validate_manual_rollback_move(mods_dir, entry)?;
    // 日志先于移动落盘，从校验到移动均使用同一个 Windows 文件句柄。
    store
        .active_manual_rollback
        .get_or_insert_with(|| ManualModRollbackTransaction { moves: Vec::new() })
        .moves
        .push(entry.clone());
    save_mod_update_rollback_store_unlocked(game_root, safe_name, store)?;
    move_opened_mod_to_vacant_path(&from, &file, &to).map_err(|error| format!("移动回档文件失败: {}", error))
}

fn recover_manual_rollback_moves(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    store: &mut ModUpdateRollbackStore,
    keep_moves: usize,
) -> Result<(), String> {
    while manual_rollback_move_count(store) > keep_moves {
        let entry = store
            .active_manual_rollback
            .as_ref()
            .unwrap()
            .moves
            .last()
            .unwrap()
            .clone();
        let (from, to) = manual_rollback_move_paths(mods_dir, &entry)?;
        let conflict = |error| {
            format!("回档文件已变化或发生冲突，已保留日志和文件: {error}")
        };
        let file = match (manual_rollback_path_exists(&from)?, manual_rollback_path_exists(&to)?) {
            (false, true) => {
                let mut file = open_mod_to_rename(&to)?;
                verify_recovery_mod(
                    &to, &mut file, &entry.sha1, entry.file_identity.as_ref(), "回档暂存文件",
                ).map_err(conflict)?;
                move_opened_mod_to_vacant_path(&to, &file, &from)
                    .map_err(|error| format!("撤销回档移动失败: {}", error))?;
                file
            }
            (true, false) => {
                let mut file = crate::downloader::fs::open_stable_read(&from)?;
                verify_recovery_mod(
                    &from, &mut file, &entry.sha1, entry.file_identity.as_ref(), "回档源文件",
                ).map_err(conflict)?;
                file
            }
            _ => {
                return Err(format!(
                    "回档文件已变化或发生冲突，已保留日志和文件: {} -> {}",
                    entry.from_file_name, entry.to_file_name
                ))
            }
        };
        // 每次逆向移动后都保存进度，避免同名路径在再次恢复时被误认。
        store.active_manual_rollback.as_mut().unwrap().moves.pop();
        save_mod_update_rollback_store_unlocked(game_root, safe_name, store)?;
        drop(file);
    }
    if keep_moves == 0 && store.active_manual_rollback.is_some() {
        store.active_manual_rollback = None;
        save_mod_update_rollback_store_unlocked(game_root, safe_name, store)?;
    }
    Ok(())
}

fn rollback_current_mod_path(
    mods_dir: &Path,
    record: &ModUpdateRollbackRecord,
) -> Result<PathBuf, String> {
    let file_name = safe_path_name(&record.new_file_name, "文件名")?;
    let toggled_name = match strip_disabled_suffix_case_insensitive(&file_name) {
        Some(base) => base.to_string(),
        None => format!("{}.disabled", file_name),
    };
    let expected = mods_dir.join(&file_name);
    let toggled = mods_dir.join(toggled_name);
    let hash = |path: &Path| {
        manual_rollback_file_hash(path).map_err(|error| format!("检查预期新版路径失败: {}", error))
    };
    let expected_hash = hash(&expected)?;
    let toggled_hash = hash(&toggled)?;
    if expected_hash.is_none() && toggled_hash.is_none() {
        return Err("预期新版文件不存在，回档记录可能已过期，已拒绝自动回档".to_string());
    }
    if record.new_sha1.is_empty() {
        // 旧记录没有哈希，只能回档仍位于原名称的唯一文件。
        return match (expected_hash, toggled_hash) {
            (Some(_), None) => Ok(expected),
            _ => Err("新版启停状态不明确且记录缺少哈希，已拒绝自动回档".to_string()),
        };
    }
    let matches = |value: Option<String>| {
        value.is_some_and(|hash| hash.eq_ignore_ascii_case(&record.new_sha1))
    };
    match (matches(expected_hash), matches(toggled_hash)) {
        (true, false) => Ok(expected),
        (false, true) => Ok(toggled),
        (true, true) => Err("两个启停文件均匹配新版哈希，无法确认要回档的文件".to_string()),
        (false, false) => Err("新版文件已被修改，已拒绝自动回档".to_string()),
    }
}

fn prepare_mod_rollback(
    mods_dir: &Path,
    record: &ModUpdateRollbackRecord,
) -> Result<PreparedModRollback, String> {
    crate::downloader::fs::ensure_managed_path_safe(mods_dir)?;
    let old_file_name = safe_path_name(&record.old_file_name, "文件名")?;
    let old_backup_file_name = safe_path_name(&record.old_backup_file_name, "文件名")?;
    if !is_old_mod_backup_name(&old_backup_file_name) {
        return Err("旧版备份文件名无效".to_string());
    }
    let old_backup_path = mods_dir.join(old_backup_file_name);
    let new_path = rollback_current_mod_path(mods_dir, record)?;
    let new_name = new_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("回档文件名无效")?;
    let disabled = strip_disabled_suffix_case_insensitive(new_name).is_some();
    let old_base = strip_disabled_suffix_case_insensitive(&old_file_name).unwrap_or(&old_file_name);
    let restore_name = if disabled {
        format!("{}.disabled", old_base)
    } else {
        old_base.to_string()
    };
    let old_restore_path = mods_dir.join(restore_name);
    // 只移动哈希匹配的新版。另一启停文件可以独立存在，真实恢复目标被占用则拒绝。
    if !same_mod_path(&old_restore_path, &new_path)
        && manual_rollback_path_exists(&old_restore_path)
            .map_err(|error| format!("检查旧版恢复路径失败: {}", error))?
    {
        return Err("旧版恢复目标已被其他文件占用，已拒绝自动回档".to_string());
    }
    let target = next_old_mod_backup_path(&new_path, new_name)?;
    let displace_new = prepare_manual_rollback_move(&new_path, &target)?;
    if !record.new_sha1.is_empty() && !displace_new.sha1.eq_ignore_ascii_case(&record.new_sha1) {
        return Err("新版文件已被修改，已拒绝自动回档".to_string());
    }
    let restore_old = prepare_manual_rollback_move(&old_backup_path, &old_restore_path)?;
    if record
        .old_sha1
        .as_deref()
        .is_some_and(|expected| !restore_old.sha1.eq_ignore_ascii_case(expected))
    {
        return Err("旧版备份已被修改，已拒绝自动回档".to_string());
    }
    Ok(PreparedModRollback {
        restore_path: old_restore_path,
        moves: vec![displace_new, restore_old],
    })
}

fn prepare_manual_rollback_move(from: &Path, to: &Path) -> Result<ManualModRollbackMove, String> {
    crate::downloader::fs::ensure_managed_path_safe(from)?;
    crate::downloader::fs::ensure_managed_path_safe(to)?;
    let file_name = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .ok_or_else(|| "回档文件名无效".to_string())
    };
    let mut file = crate::downloader::fs::open_stable_read(from)?;
    let snapshot = mod_file_snapshot(from, &mut file, None)?;
    Ok(ManualModRollbackMove {
        from_file_name: file_name(from)?,
        to_file_name: file_name(to)?,
        sha1: snapshot.sha1,
        file_identity: Some(snapshot.identity),
    })
}

#[cfg(test)]
fn rollback_single_mod_update(
    mods_dir: &Path,
    record: &ModUpdateRollbackRecord,
) -> Result<ModRollbackSwap, String> {
    let prepared = prepare_mod_rollback(mods_dir, record)?;
    let mut completed = Vec::new();
    for entry in &prepared.moves {
        let result = validate_manual_rollback_move(mods_dir, entry).and_then(|(from, to, file)| {
            move_opened_mod_to_vacant_path(&from, &file, &to)?;
            Ok((to, from))
        });
        match result {
            Ok(moved) => completed.push(moved),
            Err(error) => return Err(restore_after_swap_failure(error, &completed)),
        }
    }
    let (_, backup_path) = completed.pop().ok_or("回档没有文件移动")?;
    Ok(ModRollbackSwap {
        backup_path,
        restore_path: prepared.restore_path,
        displaced: completed,
        finished: false,
    })
}

#[cfg(test)]
fn save_mod_update_rollback_record(
    game_root: &Path,
    safe_name: &str,
    record: ModUpdateRollbackRecord,
) -> Result<(), String> {
    save_mod_update_rollback_records(game_root, safe_name, vec![record])
}

#[cfg(test)]
fn save_mod_update_rollback_records(
    game_root: &Path,
    safe_name: &str,
    records: Vec<ModUpdateRollbackRecord>,
) -> Result<(), String> {
    let records = records
        .into_iter()
        .filter(|record| !record.old_backup_file_name.is_empty())
        .collect::<Vec<_>>();
    if records.is_empty() {
        return Ok(());
    }
    with_mod_update_rollback_store(game_root, safe_name, |store| {
        merge_mod_update_rollback_records(store, records);
        Ok(())
    })
}

fn merge_mod_update_rollback_records(
    store: &mut ModUpdateRollbackStore,
    records: Vec<ModUpdateRollbackRecord>,
) {
    for record in records {
        store
            .records
            .retain(|item| item.old_backup_file_name != record.old_backup_file_name);
        store.records.push(record);
    }
    store
        .records
        .sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
}

#[cfg(test)]
fn remove_invalid_mod_update_rollback_records(
    game_root: &Path,
    safe_name: &str,
    mods_dir: &Path,
    record_ids: &HashSet<String>,
) -> Result<usize, String> {
    if record_ids.is_empty() {
        return Ok(0);
    }
    with_mod_update_rollback_store(game_root, safe_name, |store| {
        Ok(retain_recoverable_mod_update_records(
            store, mods_dir, record_ids,
        ))
    })
}

fn retain_recoverable_mod_update_records(
    store: &mut ModUpdateRollbackStore,
    mods_dir: &Path,
    record_ids: &HashSet<String>,
) -> usize {
    store.records.retain(|record| {
        !record_ids.contains(&record.id)
            || (is_old_mod_backup_name(&record.old_backup_file_name)
                && mods_dir.join(&record.old_backup_file_name).is_file())
    });
    store
        .records
        .iter()
        .filter(|record| record_ids.contains(&record.id))
        .count()
}

fn save_cached_update_plans(
    game_root: &Path,
    safe_name: &str,
    plans: Vec<CachedUpdateDownloadPlan>,
    generation: &str,
) -> Result<(), String> {
    with_mod_update_rollback_store(game_root, safe_name, |store| {
        store.update_plans = plans;
        store.plan_generation = generation.to_string();
        Ok(())
    })
}

fn remove_cached_update_plans(
    game_root: &Path,
    safe_name: &str,
    removed_keys: &HashSet<String>,
) -> Result<(), String> {
    with_mod_update_rollback_store(game_root, safe_name, |store| {
        store
            .update_plans
            .retain(|plan| !removed_keys.contains(&plan.key));
        Ok(())
    })
}

fn cached_plan_to_download_plan(
    plan: &CachedUpdateDownloadPlan,
) -> Result<UpdateDownloadPlan, String> {
    let mut urls = plan.downloads.clone();
    if let Some(file_id) = plan.curseforge_file_id {
        let file_name = plan
            .curseforge_file_name
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&plan.update.latest_file_name);
        for url in curseforge_mrpack_download_candidates(file_id, file_name, "") {
            push_unique_mrpack_url(&mut urls, url);
        }
    }
    if urls.is_empty() {
        return Err(format!("{} 缺少更新下载地址", plan.update.file_name));
    }
    Ok(UpdateDownloadPlan {
        file_name: plan.update.latest_file_name.clone(),
        urls,
        cache_urls: plan.downloads.clone(),
        sha1: plan.sha1.clone(),
        source_project_id: plan.source_project_id.clone(),
        source_version_id: plan.source_version_id.clone(),
        source: plan.source.clone(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstanceDirectoryIdentity {
    volume: u64,
    file_id: [u8; 16],
    created: Option<SystemTime>,
}

#[cfg(windows)]
impl InstanceDirectoryIdentity {
    pub(crate) fn same_file_id(&self, other: &Self) -> bool {
        // ReplaceFileW 会保留被替换文件的创建时间，回滚核对实际的卷号和文件编号。
        self.volume == other.volume && self.file_id == other.file_id
    }
}

pub(crate) fn instance_directory_identity(
    path: &Path,
) -> Result<Option<InstanceDirectoryIdentity>, String> {
    file_system_identity(path, true)
}

fn identity_time_ns(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(value) => value.as_nanos() as i128,
        Err(value) => -(value.duration().as_nanos() as i128),
    }
}

fn identity_token(identity: &InstanceDirectoryIdentity) -> String {
    let created = identity
        .created
        .map(identity_time_ns)
        .map(|time| time.to_string())
        .unwrap_or_default();
    format!(
        "{:016x}:{:032x}:{created}",
        identity.volume,
        u128::from_le_bytes(identity.file_id),
    )
}

pub(crate) fn instance_directory_token(path: &Path) -> Result<Option<String>, String> {
    Ok(instance_directory_identity(path)?.as_ref().map(identity_token))
}

pub(crate) fn require_instance_directory_token(
    path: &Path,
    expected: &str,
) -> Result<InstanceDirectoryIdentity, String> {
    instance_directory_identity(path)?
        .filter(|identity| identity_token(identity) == expected)
        .ok_or_else(|| "实例目录已变化，请刷新实例列表后重试".to_string())
}

pub(crate) fn hold_instance_directory(path: &Path, expected: &str) -> Result<std::fs::File, String> {
    hold_checked_directory(path, expected, require_published_instance_token)
}

pub(crate) fn hold_directory_with_token(path: &Path, expected: &str) -> Result<std::fs::File, String> {
    hold_checked_directory(path, expected, require_instance_directory_token)
}

fn hold_checked_directory(
    path: &Path,
    expected: &str,
    check: impl Fn(&Path, &str) -> Result<InstanceDirectoryIdentity, String>,
) -> Result<std::fs::File, String> {
    check(path, expected)?;
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 允许修改目录内文件，但提交期间禁止移动或替换目录本身。
        const FILE_LIST_DIRECTORY: u32 = 1;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_SHARE_READ_WRITE: u32 = 3;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
        options.access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ_WRITE).custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(windows))]
    options.read(true);
    let handle = options.open(path).map_err(|error| format!("锁定实例目录失败: {error}"))?;
    #[cfg(windows)]
    {
        let metadata = handle.metadata().map_err(|error| error.to_string())?;
        check_identity_metadata(path, &metadata, true)?;
        if identity_token(&windows_identity_of_handle(&handle, &metadata)?) != expected {
            return Err("实例目录已变化，请刷新实例列表后重试".into());
        }
    }
    check(path, expected)?;
    Ok(handle)
}

pub(crate) fn require_published_instance_token(
    path: &Path,
    expected: &str,
) -> Result<InstanceDirectoryIdentity, String> {
    let identity = require_instance_directory_token(path, expected)?;
    crate::instance::ensure_instance_published(path)?;
    Ok(identity)
}

pub(crate) fn regular_file_token(path: &Path) -> Result<Option<String>, String> {
    Ok(file_system_snapshot(path, false)?
        .map(|(identity, metadata)| regular_snapshot_token(&identity, &metadata)))
}

pub(crate) fn opened_regular_file_token(path: &Path, file: &std::fs::File) -> Result<String, String> {
    let identity = opened_mod_file_identity(path, file)?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    Ok(regular_snapshot_token(&identity, &metadata))
}

fn regular_snapshot_token(
    identity: &InstanceDirectoryIdentity,
    metadata: &std::fs::Metadata,
) -> String {
    let modified = metadata
        .modified()
        .ok()
        .map(identity_time_ns)
        .map(|time| time.to_string())
        .unwrap_or_default();
    format!("{}:{}:{modified}", identity_token(identity), metadata.len())
}

pub(crate) fn required_regular_file_identity(path: &Path) -> Result<InstanceDirectoryIdentity, String> {
    file_system_identity(path, false)?
        .ok_or_else(|| format!("待发布文件已不存在: {}", path.display()))
}

fn file_system_identity(
    path: &Path,
    directory: bool,
) -> Result<Option<InstanceDirectoryIdentity>, String> {
    Ok(file_system_snapshot(path, directory)?.map(|(identity, _)| identity))
}

fn file_system_snapshot(
    path: &Path,
    directory: bool,
) -> Result<Option<(InstanceDirectoryIdentity, std::fs::Metadata)>, String> {
    ensure_managed_path_safe(path)?;
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取事务路径信息失败: {error}")),
    };
    check_identity_metadata(path, &metadata, directory)?;

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
        let handle = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|error| format!("打开事务路径失败: {error}"))?;
        let metadata = handle
            .metadata()
            .map_err(|error| format!("读取事务路径信息失败: {error}"))?;
        check_identity_metadata(path, &metadata, directory)?;
        let identity = windows_identity_of_handle(&handle, &metadata)?;
        Ok(Some((identity, metadata)))
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let identity = InstanceDirectoryIdentity {
            volume: metadata.dev(),
            file_id: u128::from(metadata.ino()).to_le_bytes(),
            created: metadata.created().ok(),
        };
        Ok(Some((identity, metadata)))
    }
}

fn check_identity_metadata(
    path: &Path,
    metadata: &std::fs::Metadata,
    directory: bool,
) -> Result<(), String> {
    if !online_transaction_path_is_link(metadata)
        && (directory && metadata.is_dir() || !directory && metadata.is_file())
    {
        return Ok(());
    }
    Err(format!("无法确认事务路径身份: {}", path.display()))
}

#[cfg(windows)]
fn windows_identity_of_handle(
    handle: &std::fs::File,
    metadata: &std::fs::Metadata,
) -> Result<InstanceDirectoryIdentity, String> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[repr(C)]
    struct FileIdInfo {
        volume: u64,
        file_id: [u8; 16],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandleEx(
            file: RawHandle,
            class: i32,
            info: *mut std::ffi::c_void,
            bytes: u32,
        ) -> i32;
    }
    const FILE_ID_INFO: i32 = 18;
    let mut info = std::mem::MaybeUninit::<FileIdInfo>::uninit();
    let result = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FILE_ID_INFO,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FileIdInfo>() as u32,
        )
    };
    if result == 0 {
        return Err(format!(
            "读取事务路径身份失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    let info = unsafe { info.assume_init() };
    Ok(InstanceDirectoryIdentity {
        volume: info.volume,
        file_id: info.file_id,
        created: metadata.created().ok(),
    })
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct InstanceDeletionModState {
    format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<InstanceDirectoryIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instance_name: Option<String>,
    rollback_data: Vec<u8>,
}

fn staged_instance_mod_state_path(game_root: &Path, safe_name: &str) -> PathBuf {
    game_root
        .join(CACHE_DIR)
        .join(INSTANCE_DELETE_STATE_SUBDIR)
        .join(format!(
            "{}.json",
            crate::instance::instance_storage_key(game_root, safe_name)
        ))
}

fn legacy_staged_instance_mod_state_path(game_root: &Path, safe_name: &str) -> PathBuf {
    version_dir(game_root, safe_name).join(LEGACY_INSTANCE_DELETE_STATE_FILE)
}

fn read_instance_deletion_mod_state(
    path: &Path,
) -> Result<Option<InstanceDeletionModState>, String> {
    ensure_managed_path_safe(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err("实例删除恢复文件被其他路径占用，已保留原文件".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取实例删除恢复文件失败: {}", error)),
    }
    let data =
        std::fs::read(path).map_err(|error| format!("读取实例删除恢复文件失败: {}", error))?;
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(|_| "实例删除恢复文件不是有效的删除记录，已保留原文件".to_string())
}

fn restore_staged_instance_mod_state_unlocked(
    game_root: &Path,
    safe_name: &str,
) -> Result<(), String> {
    let staged_path = staged_instance_mod_state_path(game_root, safe_name);
    if let Some(state) = read_instance_deletion_mod_state(&staged_path)? {
        if state.format != INSTANCE_DELETE_STATE_FORMAT || state.identity.is_none() {
            return Err("实例删除恢复文件格式不匹配，已保留原文件".to_string());
        }
        // 旧目录已删除或被同名新目录替代时，只清理本次删除事务的副本。
        if instance_directory_identity(&version_dir(game_root, safe_name))? == state.identity {
            restore_instance_rollback_data(game_root, safe_name, &state.rollback_data)?;
        }
        remove_instance_deletion_mod_state(&staged_path)?;
    }
    let legacy_path = legacy_staged_instance_mod_state_path(game_root, safe_name);
    if let Some(state) = read_instance_deletion_mod_state(&legacy_path)? {
        if state.format != LEGACY_INSTANCE_DELETE_STATE_FORMAT || state.identity.is_some() {
            return Err("旧版实例删除恢复文件格式不匹配，已保留原文件".to_string());
        }
        restore_instance_rollback_data(game_root, safe_name, &state.rollback_data)?;
        remove_instance_deletion_mod_state(&legacy_path)?;
    }
    Ok(())
}

fn restore_instance_rollback_data(
    game_root: &Path,
    safe_name: &str,
    data: &[u8],
) -> Result<(), String> {
    let rollback_path = readable_rollback_store_path(game_root, safe_name)?;
    match std::fs::read(&rollback_path) {
        Ok(existing) if existing == data => Ok(()),
        Ok(_) => Err("实例删除恢复记录与现有 Mod 事务冲突，两个文件均已保留".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::downloader::fs::prepare_parent(&rollback_path)?;
            write_new_store_file(&rollback_path, data)
        }
        Err(error) => Err(format!("读取 Mod 更新回档失败: {}", error)),
    }
}

fn remove_instance_deletion_mod_state(path: &Path) -> Result<(), String> {
    ensure_managed_path_safe(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("清理实例删除恢复文件失败: {}", error)),
    }
}

/// 调用方持有实例 Mod 锁，先将回档数据暂存到实例目录外。
pub(crate) fn delete_instance_with_mod_update_state(
    game_root: &Path,
    safe_name: &str,
    expected_instance_identity: &str,
) -> Result<crate::instance::DeleteVersionResult, String> {
    let (retired, state_warning) =
        retire_instance_with_mod_update_state(game_root, safe_name, expected_instance_identity, |path| {
            with_retained_instance_lock(retired_publication_lock(game_root), || {
                crate::instance::retain_instance_directory(
                    game_root,
                    path,
                    safe_name,
                    RETIRED_INSTANCES_SUBDIR,
                )
            })
        })?;
    let cleanup = retained_instance_group_id(&retired)
        .and_then(|id| retry_retired_instance_cleanup_in(game_root, id, Some(safe_name)))
        .err();
    let cleanup_path = cleanup
        .as_ref()
        .map(|_| crate::instance::explorer_path(
            if retired.exists() { &retired } else { retired.parent().unwrap_or(&retired) }
        ))
        .or_else(|| {
            state_warning.as_ref().map(|_| {
                crate::instance::explorer_path(&staged_instance_mod_state_path(
                    game_root, safe_name,
                ))
            })
        });
    let warnings: Vec<_> = [state_warning, cleanup]
        .into_iter()
        .flatten()
        .collect();
    Ok(crate::instance::DeleteVersionResult {
        cleanup_warning: (!warnings.is_empty()).then(|| warnings.join("\n")),
        cleanup_path,
    })
}

pub(crate) fn isolate_instance_with_mod_update_state(
    game_root: &Path,
    safe_name: &str,
    expected_instance_identity: &str,
) -> Result<(PathBuf, Option<String>), String> {
    let staged = staged_instance_mod_state_path(game_root, safe_name);
    retire_instance_with_mod_update_state(game_root, safe_name, expected_instance_identity, |path| {
        let state = read_instance_deletion_mod_state(&staged)?;
        crate::instance::retain_instance_directory_with_state(
            game_root, path, safe_name, ISOLATED_INSTANCES_SUBDIR, |group| {
                if let Some(state) = state {
                    let encoded = serde_json::to_vec(&state).map_err(|error| error.to_string())?;
                    write_new_store_file(&group.join(ISOLATED_MOD_STATE), &encoded)?;
                }
                Ok(())
            },
        )
    })
}

fn retired_publication_lock(game_root: &Path) -> PathBuf {
    game_root.join(CACHE_DIR).join(".retired-instance-publication.lock")
}

fn retained_group_lock(game_root: &Path, category: &str, id: &str) -> PathBuf {
    // 锁必须留在分组外，递归清理分组时也能保护其他窗口或电脑的重试。
    game_root.join(CACHE_DIR).join("retained-instance-locks").join(category).join(format!("{id}.lock"))
}

fn retained_instance_group_id(path: &Path) -> Result<&str, String> {
    path.parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|id| is_retired_instance_id(id))
        .ok_or_else(|| "已移出的实例缺少有效的保存编号".to_string())
}

fn with_retained_instance_lock<T>(
    path: PathBuf,
    action: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    #[cfg(windows)]
    let lock = crate::transaction_lock::TransactionLock::new(path);
    #[cfg(windows)]
    let _guard = lock.try_lock().map_err(|error| match error {
        crate::transaction_lock::LockError::Busy => "该实例记录正在处理，请稍后重试".to_string(),
        crate::transaction_lock::LockError::Failed(message) => message,
    })?;
    #[cfg(not(windows))]
    let lock = mod_update_state_lock(&path)?;
    #[cfg(not(windows))]
    let _guard = lock.try_lock().map_err(|_| "该实例记录正在处理，请稍后重试".to_string())?;
    action()
}

#[derive(Serialize)]
pub struct RetiredInstanceInfo {
    id: String,
    name: Option<String>,
    path: String,
    diagnostic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restore_identity: Option<String>,
}

#[tauri::command]
pub async fn list_retired_instances(game_dir: String) -> Result<Vec<RetiredInstanceInfo>, String> {
    tokio::task::spawn_blocking(move || list_retired_instances_in(&resolve_game_dir(&game_dir)))
        .await
        .map_err(|error| format!("读取待清理实例任务失败：{error}"))?
}

#[tauri::command]
pub async fn retry_retired_instance_cleanup(
    game_dir: String,
    id: String,
    name: Option<String>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let _file_task = crate::instance::begin_file_task()?;
        retry_retired_instance_cleanup_in(&resolve_game_dir(&game_dir), &id, name.as_deref())
    })
    .await
    .map_err(|error| format!("实例清理任务失败：{error}"))?
}

#[tauri::command]
pub async fn restore_isolated_instance(
    game_dir: String,
    id: String,
    name: String,
    expected_instance_identity: String,
) -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(move || {
        restore_isolated_instance_in(&game_dir, &id, &name, &expected_instance_identity)
    })
    .await
    .map_err(|error| format!("还原隔离实例任务失败：{error}"))?
}

fn restore_isolated_instance_in(
    game_dir: &str,
    id: &str,
    name: &str,
    expected_instance_identity: &str,
) -> Result<Option<String>, String> {
    let id = id.strip_prefix("isolated:")
        .filter(|id| is_retired_instance_id(id))
        .ok_or("隔离实例编号无效")?;
    let name = safe_path_name(name, "实例名")?;
    let root = resolve_game_dir(game_dir);
    let lock = checked_mod_update_lock(game_dir, &name)?;
    let _instance_guard = try_mod_maintenance_lock(&lock)?;
    if crate::launch::is_instance_running(game_dir, &name)? {
        return Err("有同名实例正在运行".to_string());
    }
    let _file_task = crate::instance::begin_file_task()?;
    with_retained_instance_lock(retained_group_lock(&root, ISOLATED_INSTANCES_SUBDIR, id), || {
        let archive = root.join(CACHE_DIR).join(ISOLATED_INSTANCES_SUBDIR);
        let group = resolve_retained_group(&archive, id)?.ok_or("隔离实例已不存在，请刷新列表")?;
        let (archived_name, source) = retained_instance_payload(&group, true)?
            .ok_or("隔离实例已不存在，请刷新列表")?;
        if archived_name != name {
            return Err("隔离记录已变化，请刷新实例列表".to_string());
        }
        let target = version_dir(&root, &name);
        ensure_managed_path_safe(&target)?;
        match std::fs::symlink_metadata(&target) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err("原位置已有同名实例，请先处理同名实例后重试".to_string()),
            Err(error) => return Err(format!("检查原实例位置失败：{error}")),
        }
        crate::downloader::fs::prepare_parent(&target)?;
        let store_lock = mod_update_store_lock(&root, &name)?;
        let _store_guard = store_lock.lock().map_err(|_| "Mod 更新回档存储锁已损坏")?;
        let archive_state = group.join(ISOLATED_MOD_STATE);
        let staged_path = staged_instance_mod_state_path(&root, &name);
        with_retained_instance_lock(staged_path.with_extension("lock"), || {
            let identity = require_instance_directory_token(&source, expected_instance_identity)?;
            let mut created_stage = false;
            let mut restore_mod_state = false;
            if let Some(state) = read_instance_deletion_mod_state(&archive_state)? {
                if state.format != INSTANCE_DELETE_STATE_FORMAT
                    || state.identity.as_ref() != Some(&identity)
                    || state.instance_name.as_deref() != Some(name.as_str())
                {
                    return Err("隔离实例与 Mod 回档副本不匹配，已保留原数据".to_string());
                }
                let official_store = readable_rollback_store_path(&root, &name)?;
                match std::fs::read(official_store) {
                    Ok(existing) if existing != state.rollback_data => {
                        return Err("已有不同的同名实例回档记录，已保留隔离实例和所有记录".to_string());
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(format!("读取实例回档记录失败：{error}")),
                }
                // 先准备旧实例归属的恢复日志。若目录移动后中断，实例恢复入口仍可继续提交。
                match read_instance_deletion_mod_state(&staged_path)? {
                    Some(existing) if existing == state => {}
                    Some(_) => return Err("已有另一项同名实例恢复记录，已保留原数据".to_string()),
                    None => {
                        let data = serde_json::to_vec(&state).map_err(|error| error.to_string())?;
                        write_new_store_file(&staged_path, &data)?;
                        created_stage = true;
                    }
                }
                restore_mod_state = true;
            }
            require_instance_directory_token(&source, expected_instance_identity)?;
            #[cfg(windows)]
            let moved = crate::windows_paths::move_path_to_vacant_name(&source, &target);
            #[cfg(not(windows))]
            let moved = std::fs::rename(&source, &target);
            if let Err(error) = moved {
                if created_stage {
                    let _ = remove_instance_deletion_mod_state(&staged_path);
                }
                return Err(format!("还原隔离实例失败：{error}"));
            }
            let warning = if restore_mod_state {
                restore_staged_instance_mod_state_unlocked(&root, &name).err()
            } else {
                None
            };
            if warning.is_none() {
                let _ = remove_instance_deletion_mod_state(&archive_state);
                let _ = std::fs::remove_dir(&group);
            }
            Ok(warning)
        })
    })
}

fn retired_instances_dir(game_root: &Path) -> Result<PathBuf, String> {
    let dir = game_root.join(CACHE_DIR).join(RETIRED_INSTANCES_SUBDIR);
    ensure_managed_path_safe(&dir)?;
    Ok(dir)
}

fn is_retired_instance_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn retained_instance_payload(group: &Path, isolated: bool) -> Result<Option<(String, PathBuf)>, String> {
    ensure_managed_path_safe(group)?;
    let mut items = std::fs::read_dir(group).map_err(|error| error.to_string())?
        .filter(|item| !isolated || !item.as_ref().is_ok_and(|entry| entry.file_name() == ISOLATED_MOD_STATE));
    let first = items.next().transpose().map_err(|error| error.to_string())?;
    let Some(item) = first else {
        return Ok(None);
    };
    let name = item
        .file_name()
        .into_string()
        .map_err(|_| "待清理的实例目录名无效")?;
    let file_type = item.file_type().map_err(|error| error.to_string())?;
    if items.next().is_some() || safe_path_name(&name, "实例名")? != name || !file_type.is_dir() {
        return Err("待清理的目录结构与实例删除记录不符".to_string());
    }
    let path = item.path();
    ensure_managed_path_safe(&path)?;
    let path = path.canonicalize().map_err(|error| error.to_string())?;
    if path.parent() != Some(group) {
        return Err("待清理实例已不在对应的暂存目录内".to_string());
    }
    Ok(Some((name, path)))
}

fn list_retired_instances_in(game_root: &Path) -> Result<Vec<RetiredInstanceInfo>, String> {
    let mut instances = list_retired_mod_state(game_root)?;
    list_retained_groups(&retired_instances_dir(game_root)?, false, &mut instances)?;
    let isolated = game_root.join(CACHE_DIR).join(ISOLATED_INSTANCES_SUBDIR);
    list_retained_groups(&isolated, true, &mut instances)?;
    instances.sort_by(|left, right| {
        left.name.cmp(&right.name).then_with(|| left.id.cmp(&right.id))
    });
    Ok(instances)
}

fn list_retained_groups(
    dir: &Path,
    isolated: bool,
    instances: &mut Vec<RetiredInstanceInfo>,
) -> Result<(), String> {
    ensure_managed_path_safe(dir)?;
    let dir = match dir.canonicalize() {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("解析实例暂存目录失败：{error}")),
    };
    let entries =
        std::fs::read_dir(dir).map_err(|error| format!("读取实例删除暂存目录失败：{error}"))?;
    // 已移出的目录本身就是持久记录，重启后直接读取，避免另外的记录与实际文件不同步。
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if !is_retired_instance_id(&id) {
            continue;
        }
        let group = entry.path();
        let (name, path, mut diagnostic) = match retained_instance_payload(&group, isolated) {
            Ok(Some((name, path))) => (Some(name), path, None),
            Ok(None) if isolated => continue,
            Ok(None) => (None, group, None),
            Err(_) if group.try_exists().ok() == Some(false) => continue,
            Err(error) => (None, group, Some(error)),
        };
        let restore_identity = if isolated && name.is_some() {
            match instance_directory_token(&path) {
                Ok(Some(token)) => Some(token),
                Ok(None) => continue,
                Err(error) => {
                    diagnostic = Some(error);
                    None
                }
            }
        } else {
            None
        };
        instances.push(RetiredInstanceInfo {
            id: if isolated { format!("isolated:{id}") } else { id },
            name,
            path: crate::instance::explorer_path(&path),
            diagnostic,
            restore_identity,
        });
    }
    Ok(())
}

fn retry_retired_instance_cleanup_in(
    game_root: &Path,
    id: &str,
    expected_name: Option<&str>,
) -> Result<(), String> {
    let dir = retired_instances_dir(game_root)?;
    if let Some(state_id) = id.strip_prefix("mod-state:") {
        return retry_retired_mod_state(game_root, state_id, expected_name);
    }
    if !is_retired_instance_id(id) {
        return Err("实例清理编号无效".to_string());
    }
    with_retained_instance_lock(retained_group_lock(game_root, RETIRED_INSTANCES_SUBDIR, id), || {
        let item = with_retained_instance_lock(retired_publication_lock(game_root), || {
            let Some(group) = resolve_retained_group(&dir, id)? else {
                return Ok(None);
            };
            let payload = retained_instance_payload(&group, false)?;
            if expected_name != payload.as_ref().map(|(name, _)| name.as_str()) {
                return Err("实例清理记录已发生变化，请刷新列表后重试".to_string());
            }
            Ok(Some((group, payload)))
        })?;
        match item {
            Some((_, Some((_, path)))) => cleanup_retired_instance(&path).map_err(|error| {
                format!("{}（{}）", error.message, crate::instance::explorer_path(&error.path))
            }),
            Some((group, None)) => std::fs::remove_dir(&group)
                .map_err(|error| format!("清理空暂存目录失败：{error}")),
            None => Ok(()),
        }
    })
}

fn resolve_retained_group(dir: &Path, id: &str) -> Result<Option<PathBuf>, String> {
    let group = dir.join(id);
    ensure_managed_path_safe(&group)?;
    let group = match group.canonicalize() {
        Ok(group) => group,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("解析保存分组失败：{error}")),
    };
    let dir = dir.canonicalize().map_err(|error| error.to_string())?;
    if group.parent() != Some(dir.as_path()) {
        return Err("目标目录已不在实例保存目录内".to_string());
    }
    Ok(Some(group))
}

fn retired_mod_state_paths(game_root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    use sha2::{Digest, Sha256};
    let root = game_root.join(CACHE_DIR).join(INSTANCE_DELETE_STATE_SUBDIR);
    let mut paths = Vec::new();
    for dir in [root.clone(), root.join("case-sensitive")] {
        ensure_managed_path_safe(&dir)?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("读取实例删除状态缓存失败: {error}")),
        };
        for entry in entries {
            let path = entry.map_err(|error| error.to_string())?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let relative = path.strip_prefix(&root).map_err(|error| error.to_string())?;
            let Some(relative) = relative.to_str() else { continue; };
            paths.push((format!("{:x}", Sha256::digest(relative.as_bytes())), path));
        }
    }
    Ok(paths)
}

fn is_retired_mod_state(
    game_root: &Path,
    path: &Path,
    state: &InstanceDeletionModState,
) -> Result<bool, String> {
    let identity = state.identity.as_ref().filter(|_| state.format == INSTANCE_DELETE_STATE_FORMAT)
        .ok_or("实例删除状态格式不匹配，已保留原文件")?;
    if let Some(name) = &state.instance_name {
        let safe_name = safe_path_name(name, "实例名")?;
        let expected = staged_instance_mod_state_path(game_root, &safe_name);
        if expected != path
            && expected.canonicalize().ok().as_deref() != Some(path.canonicalize().map_err(|error| error.to_string())?.as_path())
        {
            return Err("实例删除状态与记录中实例名不匹配".to_string());
        }
    }
    // 旧状态没有实例名。按目录身份确认原实例确实已移出，包括后来改名的情况。
    let versions = crate::instance::versions_dir(game_root);
    ensure_managed_path_safe(&versions)?;
    let dirs = match std::fs::read_dir(&versions) {
        Ok(dirs) => dirs,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(format!("检查原实例是否仍存在失败: {error}")),
    };
    for entry in dirs {
        let entry = entry.map_err(|error| error.to_string())?;
        if entry.file_type().map_err(|error| error.to_string())?.is_dir()
            && instance_directory_identity(&entry.path())?.as_ref() == Some(identity)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn list_retired_mod_state(game_root: &Path) -> Result<Vec<RetiredInstanceInfo>, String> {
    let mut items = Vec::new();
    for (id, path) in retired_mod_state_paths(game_root)? {
        let (name, diagnostic) = match read_instance_deletion_mod_state(&path) {
            Ok(Some(state)) => match is_retired_mod_state(game_root, &path, &state) {
                Ok(true) => (state.instance_name, "待清理的实例 Mod 回档状态副本".to_string()),
                Ok(false) => continue,
                Err(error) => (state.instance_name, error),
            },
            Ok(None) => continue,
            Err(error) => (None, error),
        };
        items.push(RetiredInstanceInfo {
            id: format!("mod-state:{id}"),
            name,
            path: crate::instance::explorer_path(&path),
            diagnostic: Some(diagnostic),
            restore_identity: None,
        });
    }
    items.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(items)
}

fn retry_retired_mod_state(
    game_root: &Path,
    id: &str,
    expected_name: Option<&str>,
) -> Result<(), String> {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("实例状态清理编号无效".to_string());
    }
    let Some((_, path)) = retired_mod_state_paths(game_root)?
        .into_iter().find(|(current, _)| current == id)
    else {
        return Ok(());
    };
    with_retained_instance_lock(path.with_extension("lock"), || {
        let Some(state) = read_instance_deletion_mod_state(&path)? else { return Ok(()); };
        if state.instance_name.as_deref() != expected_name || !is_retired_mod_state(game_root, &path, &state)? {
            return Err("实例清理记录已变化或仍可用于恢复，请刷新后重试".to_string());
        }
        remove_instance_deletion_mod_state(&path)
    })
}

#[derive(Debug)]
struct UnfinishedInstanceCleanup {
    path: PathBuf,
    message: String,
}

fn cleanup_retired_instance(path: &Path) -> Result<(), UnfinishedInstanceCleanup> {
    let instance_error = |error: String| UnfinishedInstanceCleanup {
        path: path.to_path_buf(),
        message: format!("实例已移出，清理剩余文件失败：{error}"),
    };
    let container = path
        .parent()
        .ok_or_else(|| instance_error("实例清理路径缺少父目录".to_string()))?;
    ensure_managed_path_safe(path).map_err(instance_error)?;
    std::fs::remove_dir_all(path).map_err(|error| instance_error(error.to_string()))?;
    let container_error = |error: String| UnfinishedInstanceCleanup {
        path: container.to_path_buf(),
        message: format!("实例已删除，清理暂存目录失败：{error}"),
    };
    ensure_managed_path_safe(container).map_err(container_error)?;
    std::fs::remove_dir(container).map_err(|error| container_error(error.to_string()))
}

fn retire_instance_with_mod_update_state(
    game_root: &Path,
    safe_name: &str,
    expected_instance_identity: &str,
    retire_instance: impl FnOnce(&Path) -> Result<PathBuf, String>,
) -> Result<(PathBuf, Option<String>), String> {
    let instance_dir = version_dir(game_root, safe_name);
    let identity = require_published_instance_token(&instance_dir, expected_instance_identity)?;
    ensure_mod_update_paths_safe(game_root, safe_name, &instance_dir.join("mods"))?;
    let expected_parent = crate::instance::versions_dir(game_root)
        .canonicalize()
        .map_err(|error| format!("解析版本目录失败: {}", error))?;
    let deletion_target = instance_dir
        .canonicalize()
        .map_err(|error| format!("解析实例目录失败: {}", error))?;
    if deletion_target.parent() != Some(expected_parent.as_path()) {
        return Err("待删除实例不在实际版本目录内".to_string());
    }
    let store_lock = mod_update_store_lock(game_root, safe_name)?;
    let _store_guard = store_lock
        .lock()
        .map_err(|_| "Mod 更新回档存储锁已损坏".to_string())?;
    let staged_path = staged_instance_mod_state_path(game_root, safe_name);
    with_retained_instance_lock(staged_path.with_extension("lock"), || {
        restore_staged_instance_mod_state_unlocked(game_root, safe_name)?;
        bind_legacy_update_cache_before_retire(game_root, safe_name, &identity)?;
        let rollback_path = readable_rollback_store_path(game_root, safe_name)?;
        let rollback_data = match std::fs::read(&rollback_path) {
            Ok(data) => Some(data),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("读取待移出实例的 Mod 回档失败: {error}")),
        };
        if let Some(data) = rollback_data {
            let state = InstanceDeletionModState {
                format: INSTANCE_DELETE_STATE_FORMAT.to_string(),
                identity: Some(identity.clone()),
                instance_name: Some(safe_name.to_string()),
                rollback_data: data,
            };
            let encoded = serde_json::to_vec(&state).map_err(|error| error.to_string())?;
            // 外部副本先落盘，移动失败或中断时仍能恢复原实例的回档状态。
            crate::downloader::fs::prepare_parent(&staged_path)?;
            write_new_store_file(&staged_path, &encoded)?;
            if let Err(error) = std::fs::remove_file(&rollback_path) {
                let cleanup = remove_instance_deletion_mod_state(&staged_path);
                return Err(format!(
                    "迁移实例 Mod 回档失败: {}; 清理结果: {:?}",
                    error, cleanup
                ));
            }
        }
        if instance_directory_identity(&instance_dir)?.as_ref() != Some(&identity) {
            return Err("移出前实例目录已变化，已保留恢复记录".to_string());
        }
        let retired = match retire_instance(&deletion_target) {
            Ok(path) => path,
            Err(error) => {
                return Err(match restore_staged_instance_mod_state_unlocked(game_root, safe_name) {
                    Ok(()) => error,
                    Err(restore_error) => format!("{error}；恢复 Mod 回档失败: {restore_error}"),
                });
            }
        };
        let retired_identity = instance_directory_identity(&retired).ok().flatten();
        if retired_identity.as_ref() != Some(&identity) {
            return Err(format!(
                "移出的目录无法确认是原实例，已停止清理，请检查 {}",
                crate::instance::explorer_path(&retired)
            ));
        }
        let state_warning = remove_instance_deletion_mod_state(&staged_path).err();
        Ok((retired, state_warning))
    })
}

fn load_mod_update_rollback_store(
    game_root: &Path,
    safe_name: &str,
) -> Result<ModUpdateRollbackStore, String> {
    let store_lock = mod_update_store_lock(game_root, safe_name)?;
    let _guard = store_lock
        .lock()
        .map_err(|_| "Mod 更新回档存储锁已损坏".to_string())?;
    load_mod_update_rollback_store_unlocked(game_root, safe_name)
}

fn load_mod_update_rollback_store_unlocked(
    game_root: &Path,
    safe_name: &str,
) -> Result<ModUpdateRollbackStore, String> {
    let mods_dir = version_dir(game_root, safe_name).join("mods");
    ensure_mod_update_paths_safe(game_root, safe_name, &mods_dir)?;
    read_bound_mod_update_rollback_store(game_root, safe_name, false)
}

fn read_bound_mod_update_rollback_store(
    game_root: &Path,
    safe_name: &str,
    for_launch: bool,
) -> Result<ModUpdateRollbackStore, String> {
    let path = readable_rollback_store_path(game_root, safe_name)?;
    let current_identity = instance_directory_identity(&version_dir(game_root, safe_name))?;
    let Some(mut store) = read_mod_update_rollback_file(&path)? else {
        return Ok(ModUpdateRollbackStore {
            instance_identity: current_identity,
            ..empty_mod_update_rollback_store()
        });
    };
    if store.instance_identity.is_none() || store.instance_identity != current_identity {
        if rollback_store_has_in_flight_changes(&store) {
            // 复制还原的实例可能只留下旧来源或旧备份记录。启动保留原日志，由 Mod 管理核对归属。
            if for_launch && !rollback_store_has_uncommitted_files(&store) {
                return Ok(ModUpdateRollbackStore {
                    instance_identity: current_identity,
                    ..empty_mod_update_rollback_store()
                });
            }
            return Err(format!(
                "未完成的 Mod 回档事务归属待核验，已保留原日志 {}",
                path.display()
            ));
        }
        // 同名实例可能已被替换。已完成记录留在日志待核验，不能参与新实例的回档或清理。
        if !store.records.is_empty() {
            store.pending_verification.push(UnboundModRollbackRecords {
                instance_identity: store.instance_identity.take(),
                records: std::mem::take(&mut store.records),
            });
        }
        store.instance_identity = current_identity;
        store.update_plans.clear();
        store.plan_generation.clear();
    }
    if store.version != UPDATE_CACHE_VERSION {
        // 升级时只丢弃无法关联的下载计划，已有回档记录必须保留。
        store.version = UPDATE_CACHE_VERSION;
        store.update_plans.clear();
        store.plan_generation.clear();
    }
    Ok(store)
}

fn read_mod_update_rollback_file(path: &Path) -> Result<Option<ModUpdateRollbackStore>, String> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取 Mod 更新回档失败: {error}")),
    };
    // 日志损坏时保留原数据，避免覆盖仍可用于手动恢复的记录。
    serde_json::from_slice(&data).map(Some).map_err(|error| {
        format!("Mod 更新回档数据损坏，原文件已保留，可修复或备份后重试: {error}")
    })
}

fn empty_mod_update_rollback_store() -> ModUpdateRollbackStore {
    ModUpdateRollbackStore {
        version: UPDATE_CACHE_VERSION,
        ..ModUpdateRollbackStore::default()
    }
}

fn rollback_store_has_uncommitted_files(store: &ModUpdateRollbackStore) -> bool {
    store.active_transaction.is_some() || store.active_manual_rollback.is_some()
}

fn rollback_store_has_in_flight_changes(store: &ModUpdateRollbackStore) -> bool {
    rollback_store_has_uncommitted_files(store)
        || store.active_backup_deletion.is_some()
        || store.pending_restored_sources.is_some()
}

fn with_mod_update_rollback_store<T>(
    game_root: &Path,
    safe_name: &str,
    mutate: impl FnOnce(&mut ModUpdateRollbackStore) -> Result<T, String>,
) -> Result<T, String> {
    let store_lock = mod_update_store_lock(game_root, safe_name)?;
    let _guard = store_lock
        .lock()
        .map_err(|_| "Mod 更新回档存储锁已损坏".to_string())?;
    let mut store = load_mod_update_rollback_store_unlocked(game_root, safe_name)?;
    let result = mutate(&mut store)?;
    save_mod_update_rollback_store_unlocked(game_root, safe_name, &store)?;
    Ok(result)
}

fn save_mod_update_rollback_store_unlocked(
    game_root: &Path,
    safe_name: &str,
    store: &ModUpdateRollbackStore,
) -> Result<(), String> {
    let path = mod_update_rollback_path(game_root, safe_name);
    ensure_managed_path_safe(&path)?;
    let current_identity = instance_directory_identity(&version_dir(game_root, safe_name))?;
    if store.instance_identity != current_identity
        || (current_identity.is_none()
            && (rollback_store_has_in_flight_changes(store) || !store.records.is_empty()))
    {
        return Err(format!("实例目录已变化，原回档日志已保留: {}", path.display()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let data = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    let previous = readable_rollback_store_path(game_root, safe_name)?;
    if previous != path {
        // 先迁移原记录，再更新内容。中断时可读任一位置，删除后也不会复活旧记录。
        atomic_move_store_file(&previous, &path, false)?;
    }
    write_atomic_store_file(&path, data.as_bytes())
}

fn write_atomic_store_file(path: &Path, data: &[u8]) -> Result<(), String> {
    write_store_file(path, data, true)
}

fn write_new_store_file(path: &Path, data: &[u8]) -> Result<(), String> {
    write_store_file(path, data, false)
}

fn write_store_file(path: &Path, data: &[u8], replace: bool) -> Result<(), String> {
    ensure_managed_path_safe(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| "数据存储路径无效".to_string())?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "数据存储文件名无效".to_string())?;
    let counter = MOD_UPDATE_STORE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(
        ".{}.{}.{}.tmp",
        file_name,
        std::process::id(),
        counter
    ));
    let write_result = (|| -> Result<(), String> {
        ensure_managed_path_safe(&temp_path)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|e| format!("创建数据临时文件失败: {}", e))?;
        file.write_all(data)
            .map_err(|e| format!("写入数据临时文件失败: {}", e))?;
        file.sync_all()
            .map_err(|e| format!("同步数据临时文件失败: {}", e))?;
        drop(file);
        atomic_move_store_file(&temp_path, path, replace)
    })();
    if write_result.is_err() && ensure_managed_path_safe(&temp_path).is_ok() {
        let _ = std::fs::remove_file(&temp_path);
    }
    write_result
}

#[cfg(windows)]
fn atomic_move_store_file(
    temp_path: &Path,
    target_path: &Path,
    replace: bool,
) -> Result<(), String> {
    ensure_managed_path_safe(temp_path)?;
    ensure_managed_path_safe(target_path)?;

    #[link(name = "Kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, target: *const u16, flags: u32) -> i32;
    }

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let existing = crate::windows_paths::extended_path_wide(temp_path)
        .map_err(|e| format!("解析数据临时文件路径失败: {}", e))?;
    let target = crate::windows_paths::extended_path_wide(target_path)
        .map_err(|e| format!("解析数据文件路径失败: {}", e))?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    let replaced = unsafe { MoveFileExW(existing.as_ptr(), target.as_ptr(), flags) };
    if replaced == 0 {
        Err(format!(
            "原子替换数据文件失败: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_move_store_file(
    temp_path: &Path,
    target_path: &Path,
    replace: bool,
) -> Result<(), String> {
    ensure_managed_path_safe(temp_path)?;
    ensure_managed_path_safe(target_path)?;
    if !replace {
        std::fs::hard_link(temp_path, target_path)
            .map_err(|error| format!("原子发布数据文件失败: {}", error))?;
        return std::fs::remove_file(temp_path)
            .map_err(|error| format!("清理数据源文件失败: {}", error));
    }
    std::fs::rename(temp_path, target_path).map_err(|e| format!("原子替换数据文件失败: {}", e))
}

fn readable_rollback_store_path(game_root: &Path, safe_name: &str) -> Result<PathBuf, String> {
    let path = mod_update_rollback_path(game_root, safe_name);
    ensure_managed_path_safe(&path)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(exact_legacy_instance_sidecar_path(game_root, safe_name, &path)?.unwrap_or(path))
        }
        Err(error) => Err(format!("检查 Mod 更新回档文件失败: {}", error)),
    }
}

fn mod_update_rollback_path(game_root: &Path, safe_name: &str) -> PathBuf {
    game_root
        .join(CACHE_DIR)
        .join(UPDATE_ROLLBACK_SUBDIR)
        .join(format!(
            "{}.json",
            crate::instance::instance_storage_key(game_root, safe_name)
        ))
}

fn mod_update_rollback_id(old_file_name: &str, new_file_name: &str, updated_at_ms: u64) -> String {
    format!(
        "{}|{}|{}",
        mod_cache_key(old_file_name),
        mod_cache_key(new_file_name),
        updated_at_ms
    )
}

fn new_mod_update_transaction_id() -> String {
    format!(
        "{}-{}-{}",
        now_ms(),
        std::process::id(),
        MOD_UPDATE_STORE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn is_old_mod_backup_name(file_name: &str) -> bool {
    file_name.to_ascii_lowercase().ends_with(OLD_MOD_SUFFIX)
}

fn updated_cache_file(
    plan: &UpdateDownloadPlan,
    file_name: &str,
    size: u64,
    modified_ms: u64,
    sha1: String,
    sha512: String,
    fingerprint: u32,
    old: Option<&CachedModFile>,
) -> CachedModFile {
    let mut entry = old
        .filter(|old| {
            old.sha1
                .as_deref()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(&sha1))
        })
        .cloned()
        .unwrap_or_default();
    entry.file_name = file_name.to_string();
    entry.rel = format!("mods/{}", file_name);
    entry.size = size;
    entry.modified_ms = modified_ms;
    entry.sha1 = Some(sha1);
    entry.sha512 = Some(sha512);
    entry.fingerprint = Some(fingerprint);
    set_cached_mod_source(
        &mut entry,
        &plan.source,
        &plan.source_project_id,
        &plan.source_version_id,
        &plan.cache_urls,
    );
    entry
}

fn set_cached_mod_source(
    entry: &mut CachedModFile,
    source: &str,
    project_id: &str,
    version_id: &str,
    downloads: &[String],
) {
    // 这是明确安装或由已确认项目更新得到的来源，与哈希查找的别名分开保存。
    entry.installed_project = Some(InstalledModProject {
        source: source.to_string(),
        project_id: project_id.to_string(),
    });
    entry.source = Some(source.to_string());
    entry.project_id = Some(project_id.to_string());
    entry.current_id = Some(version_id.to_string());
    if source == "modrinth" {
        entry.modrinth_project_id = Some(project_id.to_string());
        entry.modrinth_version_id = Some(version_id.to_string());
        entry.modrinth_checked = true;
        entry.modrinth_miss = SourceLookupMiss::Unconfirmed;
        entry.mrpack_source = Some(source.to_string());
        if !downloads.is_empty() {
            entry.mrpack_downloads = downloads.to_vec();
        }
    } else {
        entry.curseforge_project_id = project_id.parse().ok();
        entry.curseforge_file_id = version_id.parse().ok();
        entry.curseforge_checked = true;
        entry.curseforge_miss = SourceLookupMiss::Unconfirmed;
        if entry.mrpack_downloads.is_empty() {
            entry.mrpack_source = Some(source.to_string());
            if !downloads.is_empty() {
                entry.mrpack_downloads = downloads.to_vec();
            }
        }
    }
}

pub(crate) struct InstalledModSource {
    pub path: PathBuf,
    pub sha1: String,
    pub source: &'static str,
    pub project_id: String,
    pub version_id: String,
    pub downloads: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurseForgeSourceCache {
    instance_identity: InstanceDirectoryIdentity,
    files: BTreeMap<String, Vec<CurseForgeFileSource>>,
}

fn curseforge_source_cache_path(game_root: &Path, safe_name: &str) -> PathBuf {
    game_root
        .join(CACHE_DIR)
        .join(CURSEFORGE_SOURCES_SUBDIR)
        .join(format!(
            "{}.json",
            crate::instance::instance_storage_key(game_root, safe_name),
        ))
}

fn read_curseforge_source_cache(
    path: &Path,
    identity: &InstanceDirectoryIdentity,
) -> Result<BTreeMap<String, Vec<CurseForgeFileSource>>, String> {
    ensure_managed_path_safe(path)?;
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(format!("读取 CurseForge 文件来源失败: {error}")),
    };
    let cache: CurseForgeSourceCache = serde_json::from_slice(&data)
        .map_err(|error| format!("解析 CurseForge 文件来源失败: {error}"))?;
    Ok(if &cache.instance_identity == identity {
        cache.files
    } else {
        BTreeMap::new()
    })
}

pub(crate) fn load_verified_curseforge_sources(
    game_root: &Path,
    safe_name: &str,
) -> Result<BTreeMap<String, Vec<CurseForgeFileSource>>, String> {
    let Some(identity) = instance_directory_identity(&version_dir(game_root, safe_name))? else {
        return Ok(BTreeMap::new());
    };
    read_curseforge_source_cache(
        &curseforge_source_cache_path(game_root, safe_name),
        &identity,
    )
}

pub(crate) fn save_verified_curseforge_sources(
    game_root: &Path,
    safe_name: &str,
    sources: Vec<(String, CurseForgeFileSource)>,
) -> Result<(), String> {
    save_verified_curseforge_sources_on_instance(game_root, safe_name, sources, None)
}

pub(crate) fn save_verified_curseforge_sources_on_instance(
    game_root: &Path,
    safe_name: &str,
    sources: Vec<(String, CurseForgeFileSource)>,
    expected_instance: Option<&InstanceDirectoryIdentity>,
) -> Result<(), String> {
    if sources.is_empty() {
        return Ok(());
    }
    let store_lock = mod_update_store_lock(game_root, safe_name)?;
    let _guard = store_lock
        .lock()
        .map_err(|_| "Mod 更新存储锁已损坏".to_string())?;
    let identity =
        instance_directory_identity(&version_dir(game_root, safe_name))?.ok_or("实例目录已移除")?;
    if expected_instance.is_some_and(|expected| expected != &identity) {
        return Err("保存 CurseForge 文件来源时实例目录已变化".to_string());
    }
    let path = curseforge_source_cache_path(game_root, safe_name);
    let mut files = read_curseforge_source_cache(&path, &identity)?;
    for (relative, source) in sources {
        let entries = files.entry(relative).or_default();
        // 仍可能回档到旧文件，因此不同摘要保留各自的已核验来源。
        if let Some(existing) = entries.iter_mut().find(|entry| {
            entry.sha1 == source.sha1
                && entry.project_id == source.project_id
                && entry.file_id == source.file_id
        }) {
            existing.class_id = source.class_id.or(existing.class_id);
            for url in source.downloads {
                existing.add_platform_download(&url);
            }
        } else {
            entries.push(source);
        }
    }
    let data = serde_json::to_vec(&CurseForgeSourceCache {
        instance_identity: identity,
        files,
    })
    .map_err(|error| format!("序列化 CurseForge 文件来源失败: {error}"))?;
    std::fs::create_dir_all(path.parent().ok_or("CurseForge 文件来源目录无效")?)
        .map_err(|error| format!("创建 CurseForge 文件来源目录失败: {error}"))?;
    write_atomic_store_file(&path, &data)
        .map_err(|error| format!("保存 CurseForge 文件来源失败: {error}"))
}

pub(crate) fn cache_installed_mod_sources(
    game_root: &Path,
    safe_name: &str,
    loader: &str,
    mc_version: &str,
    sources: &[InstalledModSource],
) -> Result<(), String> {
    if sources.is_empty() {
        return Ok(());
    }
    let mut cache = load_update_cache(game_root, safe_name)
        .filter(|cache| {
            (FIRST_UNAMBIGUOUS_CF_CACHE_VERSION..=UPDATE_CACHE_VERSION).contains(&cache.version)
                && cache_runtime_matches(cache, mc_version, loader)
        })
        .unwrap_or_else(|| ModUpdateCache {
            version: UPDATE_CACHE_VERSION,
            name: safe_name.to_string(),
            mc_version: mc_version.to_string(),
            loader: loader.to_string(),
            ..ModUpdateCache::default()
        });
    let mods_dir = version_dir(game_root, safe_name).join("mods");
    let mut changed = false;
    let allow_zip = crate::mod_analyzer::instance_accepts_legacy_forge_zip(game_root, safe_name);
    let mut errors = Vec::new();
    for source in sources {
        if source.path.parent() != Some(mods_dir.as_path()) || !is_mod_file(&source.path, allow_zip) {
            continue;
        }
        let result = (|| {
            ensure_managed_path_safe(&source.path)?;
            let file_name = source
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("Mod 文件名无效")?;
            let (sha1, sha512, fingerprint, size) =
                crate::modpack_export::hash_update_candidate(&source.path)?;
            let metadata = std::fs::metadata(&source.path).map_err(|error| error.to_string())?;
            if !sha1.eq_ignore_ascii_case(&source.sha1) || metadata.len() != size {
                return Err("已提交 Mod 的内容发生变化".to_string());
            }
            let key = mod_cache_key(file_name);
            let old = cache.files.get(&key);
            let mut entry = old
                .filter(|old| {
                    old.sha1
                        .as_deref()
                        .is_some_and(|hash| hash.eq_ignore_ascii_case(&sha1))
                })
                .cloned()
                .unwrap_or_default();
            entry.file_name = file_name.to_string();
            entry.rel = format!("mods/{}", file_name);
            entry.size = size;
            entry.modified_ms = metadata
                .modified()
                .ok()
                .map(system_time_ms)
                .unwrap_or_default();
            entry.sha1 = Some(sha1);
            entry.sha512 = Some(sha512);
            entry.fingerprint = Some(fingerprint);
            set_cached_mod_source(
                &mut entry,
                source.source,
                &source.project_id,
                &source.version_id,
                &source.downloads,
            );
            if old != Some(&entry) {
                cache.files.insert(key, entry);
                changed = true;
            }
            Ok(())
        })();
        if let Err(error) = result {
            errors.push(format!("{}: {}", source.path.display(), error));
        }
    }
    if changed {
        cache.version = UPDATE_CACHE_VERSION;
        cache.checked_at = 0;
        cache.plan_generation.clear();
        cache.links.clear();
        cache.updates.clear();
        save_update_cache(game_root, safe_name, &cache)?;
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

fn mod_refresh_key(scope: &str, identity: &str, mc_version: &str, loader: &str) -> String {
    // 同一目录原地更换加载器后，新检测不能被旧配置的后台任务吞掉。
    format!("{scope}\0{identity}\0{mc_version}\0{}", loader.to_ascii_lowercase())
}

fn lock_mod_update_runtime(
    game_root: &Path, name: &str, mc_version: &str, loader: &str,
) -> Result<Vec<std::fs::File>, String> {
    let (_, sources) = crate::instance::load_version_json_preserving_library_rules(game_root, name)?;
    let files = crate::fabric_upgrade::lock_current_version_sources(&sources)?;
    let runtime = crate::instance::load_merged_version_json(game_root, name)?;
    if crate::instance::infer_mc_version(&runtime.json) != mc_version
        || !loader.eq_ignore_ascii_case(&crate::instance::detect_loader(&runtime.json, name).0)
    {
        return Err("实例的 Minecraft 版本或加载器已变化，请刷新后重新检测 Mod".into());
    }
    Ok(files)
}

fn read_mod_update_cache_view(
    game_dir: &str,
    name: &str,
    mc_version: &str,
    loader: &str,
    expected_instance_identity: &str,
) -> Result<ModUpdateCacheView, String> {
    let mutation_lock = checked_mod_update_lock(game_dir, name)?;
    let _mutation_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let instance_dir = version_dir(&game_root, &safe_name);
    let _directory = hold_instance_directory(&instance_dir, expected_instance_identity)?;
    let _configs = lock_mod_update_runtime(&game_root, &safe_name, mc_version, loader)?;
    let mods_dir = instance_dir.join("mods");
    let recovery =
        recover_mod_update_transaction_for_read(&game_root, &safe_name, &mods_dir, false)?;
    let cache = if recovery.source_warning.is_some() {
        load_update_cache_for_read(&game_root, &safe_name)
    } else {
        load_update_cache(&game_root, &safe_name)
    };
    let (files, skipped) = scan_local_mod_files_with_warnings(
        &game_root, &safe_name, cache.as_ref(), false,
    )?;
    let stale = recovery.source_warning.is_some()
        || cache
            .as_ref()
            .is_none_or(|item| cache_is_stale(item, mc_version, loader, &files, &skipped))
        || cached_update_plan_needs_rebuild(&game_root, &safe_name, cache.as_ref())?;
    let message = recovery
        .source_warning
        .unwrap_or_else(|| match (cache.as_ref(), stale) {
            (None, _) => "还没有 Mod 更新缓存".to_string(),
            (Some(_), true) => "缓存已过期，正在后台刷新".to_string(),
            (Some(cache), false) => cache
                .refresh_warning
                .clone()
                .unwrap_or_else(|| "已读取 Mod 更新缓存".to_string()),
        });
    let mut view = cache_to_view(
        name,
        mc_version,
        loader,
        cache,
        &files,
        stale,
        is_update_refreshing(&mod_refresh_key(&crate::instance::scoped_task_key(game_dir, &safe_name),
            expected_instance_identity, mc_version, loader)),
        message,
    );
    add_skipped_mod_warning(&mut view, &skipped);
    Ok(view)
}

fn add_skipped_mod_warning(view: &mut ModUpdateCacheView, skipped: &[String]) {
    if skipped.is_empty() {
        return;
    }
    let warning = format!("已跳过 {} 个无法读取的 Mod（{}）", skipped.len(),
        skipped.iter().take(8).map(String::as_str).collect::<Vec<_>>().join("、"));
    view.message = format!("{}。{}", view.message, warning);
    view.refresh_warning = Some(match view.refresh_warning.take() {
        Some(existing) => format!("{existing}。{warning}"),
        None => warning,
    });
}

fn preserve_skipped_mod_sources(
    cache: &mut ModUpdateCache,
    previous: Option<&ModUpdateCache>,
    skipped: &[String],
) {
    cache.skipped_files = skipped.to_vec();
    for name in skipped {
        let key = mod_cache_key(name);
        if let Some(file) = previous.and_then(|previous| previous.files.get(&key)) {
            cache.files.entry(key).or_insert_with(|| file.clone());
        }
    }
}

#[cfg(test)]
fn scan_local_mod_files(
    game_root: &Path,
    safe_name: &str,
    cache: Option<&ModUpdateCache>,
) -> Result<Vec<LocalModFile>, String> {
    Ok(scan_local_mod_files_with_warnings(game_root, safe_name, cache, false)?.0)
}

// 在同一文件句柄获取元数据和摘要，占用或链接文件不阻塞其余检测。
fn scan_local_mod_files_with_warnings(
    game_root: &Path,
    safe_name: &str,
    cache: Option<&ModUpdateCache>,
    hash_all: bool,
) -> Result<(Vec<LocalModFile>, Vec<String>), String> {
    let mods_dir = version_dir(game_root, safe_name).join("mods");
    ensure_managed_path_safe(&mods_dir)?;
    if !mods_dir.is_dir() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut entries = Vec::new();
    let mut local_base_counts = HashMap::new();
    let allow_zip = crate::mod_analyzer::instance_accepts_legacy_forge_zip(game_root, safe_name);
    for entry in std::fs::read_dir(&mods_dir).map_err(|e| e.to_string())? {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Some(file_name) = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
        else {
            continue;
        };
        if !crate::mod_analyzer::is_mod_archive_name(toggle_base(&file_name), allow_zip) {
            continue;
        }
        *local_base_counts
            .entry(toggle_base(&file_name).to_string())
            .or_insert(0usize) += 1;
        entries.push((file_name, path));
    }

    let cached_by_base = index_cached_toggle_aliases(cache);
    let mut files = Vec::with_capacity(entries.len());
    let mut skipped = Vec::new();
    for (file_name, path) in entries {
        let cached_any = cache.and_then(|cache| {
            cached_mod_file_by_name(cache, &cached_by_base, &local_base_counts, &file_name)
        });
        let scanned = (|| -> Result<_, String> {
            let mut file = crate::downloader::fs::open_stable_read(&path)?;
            if crate::mod_analyzer::is_zip_archive_name(toggle_base(&file_name))
                && !crate::mod_analyzer::is_legacy_forge_zip_mod(&path)?
            {
                return Ok(None);
            }
            let metadata = file.metadata().map_err(|error| error.to_string())?;
            let size = metadata.len();
            let modified_ms = metadata.modified().ok().map(system_time_ms).unwrap_or_default();
            let metadata_matches = cached_any
                .is_some_and(|item| item.size == size && item.modified_ms == modified_ms);
            let sha1 = if hash_all || metadata_matches {
                Some(crate::downloader::fs::hash_reader_sha1(&mut file, None)?)
            } else {
                None
            };
            Ok(Some((size, modified_ms, sha1)))
        })();
        let (size, modified_ms, actual_sha1) = match scanned {
            Ok(Some(scanned)) => scanned,
            Ok(None) => continue,
            Err(error) => {
                eprintln!("[mod-update] 跳过 {file_name}: {error}");
                skipped.push(file_name);
                continue;
            }
        };
        let rel = format!("mods/{file_name}");
        let enabled = strip_disabled_suffix_case_insensitive(&file_name).is_none();
        let changed = cached_any
            .zip(actual_sha1.as_deref())
            .map(|(cached, actual_sha1)| {
                !cached_file_identity_matches(cached, size, modified_ms, actual_sha1)
            })
            .unwrap_or(true);
        let cached = cached_any.filter(|_| !changed);
        let mut sources = DetectedSources::default();
        if let Some(cached) = cached {
            sources.merge(detected_sources_from_cache(cached));
        }
        // 旧缓存只有已查询标志，无法区分真正无匹配和歧义，需要重新确认空结果。
        let modrinth_checked = !changed
            && (sources.modrinth.is_some() || !sources.modrinth_miss.is_unconfirmed());
        let curseforge_checked = !changed
            && (sources.curseforge.is_some() || !sources.curseforge_miss.is_unconfirmed());
        let sha1 = if changed && !hash_all { None } else { actual_sha1 };
        let sha512 = if changed {
            None
        } else {
            cached.and_then(|item| item.sha512.clone())
        };
        let fingerprint = if changed {
            None
        } else {
            cached.and_then(|item| item.fingerprint)
        };
        let mrpack_source = if changed {
            None
        } else {
            cached.and_then(|item| item.mrpack_source.clone())
        };
        let mrpack_downloads = if changed {
            Vec::new()
        } else {
            cached
                .map(|item| item.mrpack_downloads.clone())
                .unwrap_or_default()
        };
        files.push(LocalModFile {
            cached_file_name: cached.map(|file| file.file_name.clone()),
            file_name,
            rel,
            path,
            enabled,
            size,
            modified_ms,
            changed,
            sources,
            sha1,
            sha512,
            fingerprint,
            modrinth_checked,
            curseforge_checked,
            mrpack_source,
            mrpack_downloads,
        });
    }
    skipped.sort_unstable();
    Ok((files, skipped))
}

fn cached_file_identity_matches(
    cached: &CachedModFile,
    size: u64,
    modified_ms: u64,
    actual_sha1: &str,
) -> bool {
    cached.size == size
        && cached.modified_ms == modified_ms
        && cached
            .sha1
            .as_deref()
            .is_some_and(|expected| expected.eq_ignore_ascii_case(actual_sha1))
}

fn index_cached_toggle_aliases(
    cache: Option<&ModUpdateCache>,
) -> HashMap<&str, Option<&CachedModFile>> {
    let mut by_base = HashMap::new();
    for file in cache.into_iter().flat_map(|cache| cache.files.values()) {
        by_base
            .entry(toggle_base(&file.file_name))
            .and_modify(|entry| *entry = None)
            .or_insert(Some(file));
    }
    by_base
}

fn cached_mod_file_by_name<'a>(
    cache: &'a ModUpdateCache,
    by_base: &HashMap<&str, Option<&'a CachedModFile>>,
    local_base_counts: &HashMap<String, usize>,
    file_name: &str,
) -> Option<&'a CachedModFile> {
    cache
        .files
        .get(file_name)
        .filter(|file| file.file_name == file_name)
        .or_else(|| {
            // 只有一份现存文件和一份缓存时，才允许调用方核对内容并采用启停别名。
            let base = toggle_base(file_name);
            if local_base_counts.get(base) != Some(&1) {
                return None;
            }
            let cached = by_base.get(base).copied().flatten()?;
            let disabled = strip_disabled_suffix_case_insensitive(file_name).is_some();
            (disabled != strip_disabled_suffix_case_insensitive(&cached.file_name).is_some())
                .then_some(cached)
        })
}

fn local_toggle_alias_counts(mods_dir: &Path) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    let Ok(entries) = std::fs::read_dir(mods_dir) else {
        return counts;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            // 目录只读到一部分时不能认定某个别名唯一。
            return HashMap::new();
        };
        let file_name = entry.file_name();
        if let Some(file_name) = file_name.to_str() {
            *counts
                .entry(toggle_base(file_name).to_string())
                .or_default() += 1;
        }
    }
    counts
}

fn build_update_cache(
    name: &str,
    mc_version: &str,
    loader: &str,
    files: &[LocalModFile],
    updates: Vec<ModUpdateInfo>,
) -> ModUpdateCache {
    let mut cached_files = HashMap::new();
    for file in files {
        let (source, project_id, current_id) = file.sources.legacy_identity();
        cached_files.insert(
            mod_cache_key(&file.file_name),
            CachedModFile {
                file_name: file.file_name.clone(),
                rel: file.rel.clone(),
                size: file.size,
                modified_ms: file.modified_ms,
                sha1: file.sha1.clone(),
                sha512: file.sha512.clone(),
                fingerprint: file.fingerprint,
                source,
                project_id,
                current_id,
                installed_project: file.sources.installed_project.clone(),
                modrinth_project_id: file
                    .sources
                    .modrinth
                    .as_ref()
                    .map(|source| source.project_id.clone()),
                modrinth_version_id: file
                    .sources
                    .modrinth
                    .as_ref()
                    .map(|source| source.version_id.clone()),
                curseforge_project_id: file
                    .sources
                    .curseforge
                    .as_ref()
                    .map(|source| source.project_id),
                curseforge_file_id: file
                    .sources
                    .curseforge
                    .as_ref()
                    .map(|source| source.file_id),
                modrinth_checked: file.modrinth_checked || file.sources.modrinth.is_some(),
                curseforge_checked: file.curseforge_checked || file.sources.curseforge.is_some(),
                modrinth_miss: file.sources.modrinth_miss,
                curseforge_miss: file.sources.curseforge_miss,
                mrpack_source: file.mrpack_source.clone(),
                mrpack_downloads: file.mrpack_downloads.clone(),
            },
        );
    }
    let links = source_links_from_files(files);
    ModUpdateCache {
        version: UPDATE_CACHE_VERSION,
        plan_generation: String::new(),
        name: name.to_string(),
        mc_version: mc_version.to_string(),
        loader: loader.to_string(),
        checked_at: now_secs(),
        refreshing: false,
        refresh_warning: None,
        skipped_files: Vec::new(),
        files: cached_files,
        links,
        updates,
    }
}

fn mark_files_reconciled(files: &mut [LocalModFile]) {
    for file in files {
        file.changed = false;
    }
}

fn cache_to_view(
    name: &str,
    mc_version: &str,
    loader: &str,
    cache: Option<ModUpdateCache>,
    files: &[LocalModFile],
    stale: bool,
    refreshing: bool,
    message: String,
) -> ModUpdateCacheView {
    cache_to_view_with_changed_filter(
        name, mc_version, loader, cache, files, stale, refreshing, message, true,
    )
}

fn cache_to_view_without_changed_filter(
    name: &str,
    mc_version: &str,
    loader: &str,
    cache: Option<ModUpdateCache>,
    files: &[LocalModFile],
    stale: bool,
    refreshing: bool,
    message: String,
) -> ModUpdateCacheView {
    cache_to_view_with_changed_filter(
        name, mc_version, loader, cache, files, stale, refreshing, message, false,
    )
}

fn cache_to_view_with_changed_filter(
    name: &str,
    mc_version: &str,
    loader: &str,
    cache: Option<ModUpdateCache>,
    files: &[LocalModFile],
    stale: bool,
    refreshing: bool,
    message: String,
    filter_changed: bool,
) -> ModUpdateCacheView {
    let valid_cache = cache.as_ref().filter(|item| {
        item.version == UPDATE_CACHE_VERSION && cache_runtime_matches(item, mc_version, loader)
    });
    let updates = valid_cache
        .map(|item| filter_cached_updates(&item.updates, files, filter_changed))
        .unwrap_or_default();
    // 新缓存直接保存链接；老缓存没有 links 时才用文件来源补一次显示。
    let links = valid_cache
        .map(|item| {
            if item.links.is_empty() {
                source_links_from_files(files)
            } else {
                filter_cached_links(&item.links, files, filter_changed)
            }
        })
        .unwrap_or_default();
    let refresh_warning = valid_cache.and_then(|item| item.refresh_warning.clone());
    let plan_generation = valid_cache
        .filter(|item| !stale && !item.plan_generation.is_empty())
        .map(|item| item.plan_generation.clone());
    ModUpdateCacheView {
        name: name.to_string(),
        mc_version: mc_version.to_string(),
        loader: loader.to_string(),
        checked_at: cache.map(|item| item.checked_at),
        plan_generation,
        updates,
        links,
        stale,
        refreshing,
        refresh_warning,
        message,
    }
}

fn filter_cached_updates(
    updates: &[ModUpdateInfo],
    files: &[LocalModFile],
    filter_changed: bool,
) -> Vec<ModUpdateInfo> {
    let by_key = files_by_cached_name(files);
    updates
        .iter()
        .filter_map(|update| {
            let file = by_key.get(update.file_name.as_str())?;
            if filter_changed && file.changed {
                return None;
            }
            let mut next = update.clone();
            next.file_name = file.file_name.clone();
            next.enabled = file.enabled;
            next.display_name = display_name_from_file(&file.file_name);
            let links = source_link_for_file(file);
            next.mr_url = links.mr_url;
            next.cf_url = links.cf_url;
            Some(next)
        })
        .collect()
}

fn filter_cached_links(
    links: &[ModSourceLinkInfo],
    files: &[LocalModFile],
    filter_changed: bool,
) -> Vec<ModSourceLinkInfo> {
    let by_key = files_by_cached_name(files);
    links
        .iter()
        .filter_map(|link| {
            let file = by_key.get(link.file_name.as_str())?;
            if filter_changed && file.changed {
                return None;
            }
            Some(ModSourceLinkInfo {
                file_name: file.file_name.clone(),
                mr_url: link.mr_url.clone(),
                cf_url: link.cf_url.clone(),
                modrinth_checked: link.modrinth_checked,
                curseforge_checked: link.curseforge_checked,
            })
        })
        .filter(|item| !item.mr_url.is_empty() || !item.cf_url.is_empty())
        .collect()
}

fn source_links_from_files(files: &[LocalModFile]) -> Vec<ModSourceLinkInfo> {
    files
        .iter()
        .map(source_link_for_file)
        .filter(|item| !item.mr_url.is_empty() || !item.cf_url.is_empty())
        .collect()
}

fn source_link_for_file(file: &LocalModFile) -> ModSourceLinkInfo {
    ModSourceLinkInfo {
        file_name: file.file_name.clone(),
        mr_url: file
            .sources
            .modrinth
            .as_ref()
            .map(|source| format!("https://modrinth.com/mod/{}", source.project_id))
            .unwrap_or_default(),
        cf_url: file
            .sources
            .curseforge
            .as_ref()
            .map(|source| format!("https://www.curseforge.com/projects/{}", source.project_id))
            .unwrap_or_default(),
        modrinth_checked: file.modrinth_checked || file.sources.modrinth.is_some(),
        curseforge_checked: file.curseforge_checked || file.sources.curseforge.is_some(),
    }
}

fn curseforge_mrpack_download_candidates(
    file_id: u32,
    file_name: &str,
    api_download_url: &str,
) -> Vec<String> {
    let mut urls = Vec::new();
    if file_id > 0 && !file_name.is_empty() {
        let encoded_name = urlencoding::encode(file_name);
        push_unique_mrpack_url(
            &mut urls,
            format!(
                "https://edge.forgecdn.net/files/{}/{}/{}",
                file_id / 1000,
                file_id % 1000,
                encoded_name
            ),
        );
        push_unique_mrpack_url(
            &mut urls,
            format!(
                "https://mediafilez.forgecdn.net/files/{}/{}/{}",
                file_id / 1000,
                file_id % 1000,
                encoded_name
            ),
        );
        push_unique_mrpack_url(
            &mut urls,
            format!(
                "https://media.forgecdn.net/files/{}/{}/{}",
                file_id / 1000,
                file_id % 1000,
                encoded_name
            ),
        );
    }
    if !api_download_url.is_empty() {
        push_unique_mrpack_url(&mut urls, api_download_url.to_string());
    }
    urls
}

fn push_unique_mrpack_url(urls: &mut Vec<String>, url: String) {
    let normalized = url.trim();
    if normalized.is_empty() || urls.iter().any(|existing| existing == normalized) {
        return;
    }
    urls.push(normalized.to_string());
}

fn unique_strings(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .iter()
        .filter_map(|value| {
            let value = value.trim();
            if value.is_empty() || !seen.insert(value.to_string()) {
                return None;
            }
            Some(value.to_string())
        })
        .collect()
}

fn unique_u32(values: &[u32]) -> Vec<u32> {
    let mut seen = HashSet::new();
    values
        .iter()
        .copied()
        .filter(|value| seen.insert(*value))
        .collect()
}

fn cached_update_plan_needs_rebuild(
    game_root: &Path,
    safe_name: &str,
    cache: Option<&ModUpdateCache>,
) -> Result<bool, String> {
    let Some(cache) = cache.filter(|cache| !cache.updates.is_empty()) else {
        return Ok(false);
    };
    // 兼容无代际缓存和列表、计划分开写入时的中断恢复。
    Ok(cache.plan_generation.is_empty()
        || load_mod_update_rollback_store(game_root, safe_name)?.plan_generation
            != cache.plan_generation)
}

fn cache_is_stale(
    cache: &ModUpdateCache,
    mc_version: &str,
    loader: &str,
    files: &[LocalModFile],
    skipped: &[String],
) -> bool {
    if cache.version != UPDATE_CACHE_VERSION || !cache_runtime_matches(cache, mc_version, loader) {
        return true;
    }
    if skipped_mods_changed(cache, skipped) {
        return true;
    }
    // 部分来源未确认时仍可执行已核实计划，按现有缓存时限或手动操作重试。
    if cache.refresh_warning.is_none() && cache_source_checks_pending(cache, skipped) {
        return true;
    }
    if update_cache_expired(cache) {
        return true;
    }
    let skipped_count = skipped.iter().filter(|name| cache.files.contains_key(&mod_cache_key(name))).count();
    cache.files.len().saturating_sub(skipped_count) != files.len() || local_file_sources_changed(cache, files)
}

fn skipped_mods_changed(cache: &ModUpdateCache, skipped: &[String]) -> bool {
    cache.skipped_files.iter().any(|name| !skipped.contains(name))
}

fn cache_source_checks_pending(cache: &ModUpdateCache, skipped: &[String]) -> bool {
    cache.files.values().any(|file| {
        // 缓存需要记住“没查到”这个结果，否则没有平台来源的 Mod 会每次打开都重查。
        !skipped.contains(&file.file_name) && (!file.modrinth_checked || !file.curseforge_checked)
    })
}

fn update_cache_expired(cache: &ModUpdateCache) -> bool {
    if cache.refreshing {
        return true;
    }
    now_secs().saturating_sub(cache.checked_at) > UPDATE_CACHE_TTL.as_secs()
}

fn local_cache_changed(cache: &ModUpdateCache, files: &[LocalModFile]) -> bool {
    cache.files.len() != files.len() || local_file_sources_changed(cache, files)
}

fn local_file_sources_changed(cache: &ModUpdateCache, files: &[LocalModFile]) -> bool {
    files.iter().any(|file| {
        let name = file.cached_file_name.as_deref().unwrap_or(&file.file_name);
        let Some(cached) = cache.files.get(name) else {
            return true;
        };
        cached.size != file.size
            || cached.modified_ms != file.modified_ms
            || cached.sha1.as_deref() != file.sha1.as_deref()
    })
}

fn local_mod_snapshot(
    files: &mut [LocalModFile],
) -> Result<Vec<(String, u64, u64, String)>, String> {
    let mut snapshot = files
        .iter_mut()
        .map(|file| {
            let sha1 = match &file.sha1 {
                Some(sha1) => sha1.clone(),
                None => {
                    let sha1 = crate::downloader::fs::hash_file_sha1(&file.path)?;
                    file.sha1 = Some(sha1.clone());
                    sha1
                }
            };
            Ok((
                mod_cache_key(&file.file_name),
                file.size,
                file.modified_ms,
                sha1,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    snapshot.sort_unstable();
    Ok(snapshot)
}

fn inherit_cached_updates(
    cache: Option<&ModUpdateCache>,
    files: &[LocalModFile],
) -> Vec<ModUpdateInfo> {
    let Some(cache) = cache else {
        return Vec::new();
    };
    filter_cached_updates(&cache.updates, files, true)
}

fn cache_runtime_matches(cache: &ModUpdateCache, mc_version: &str, loader: &str) -> bool {
    cache.mc_version == mc_version && cache.loader == loader
}

fn load_update_cache(game_root: &Path, safe_name: &str) -> Option<ModUpdateCache> {
    let data = read_mod_update_cache_data(game_root, safe_name).ok()??;
    let mut cache: ModUpdateCache = serde_json::from_str(&data).ok()?;
    if cache.version < FIRST_UNAMBIGUOUS_CF_CACHE_VERSION {
        // 旧版未区分显式来源与指纹猜测，保留文件身份，重新核对 CurseForge 项目归属。
        for file in cache.files.values_mut() {
            file.curseforge_project_id = None;
            file.curseforge_file_id = None;
            file.curseforge_checked = false;
            if file.source.as_deref() == Some("curseforge") {
                file.source = None;
                file.project_id = None;
                file.current_id = None;
            }
            if file.mrpack_source.as_deref() == Some("curseforge") {
                file.mrpack_source = None;
                file.mrpack_downloads.clear();
            }
        }
    }
    if cache.version < FIRST_VERIFIED_MR_CACHE_VERSION {
        for file in cache.files.values_mut() {
            let recorded_install = file.installed_project.as_ref().is_some_and(|project| {
                project.source == "modrinth"
                    && file.modrinth_project_id.as_deref() == Some(project.project_id.as_str())
                    && file.modrinth_version_id.is_some()
            });
            if recorded_install {
                continue;
            }
            file.modrinth_project_id = None;
            file.modrinth_version_id = None;
            file.modrinth_checked = false;
            if file.source.as_deref() == Some("modrinth") {
                file.source = None;
                file.project_id = None;
                file.current_id = None;
            }
            if file.mrpack_source.as_deref() == Some("modrinth") {
                file.mrpack_source = None;
                file.mrpack_downloads.clear();
            }
        }
        if cache.version >= FIRST_UNAMBIGUOUS_CF_CACHE_VERSION {
            for file in cache.files.values_mut() {
                // 旧版只在可确定原选择时迁移，两个平台互相矛盾时等待用户确认来源。
                let known = detected_sources_from_cache(file);
                if known.curseforge.is_none() {
                    file.curseforge_checked = false;
                }
                let source = match (known.modrinth.as_ref(), known.curseforge) {
                    (Some(mr), None) => Some(("modrinth", mr.project_id.clone())),
                    (None, Some(cf)) => Some(("curseforge", cf.project_id.to_string())),
                    (Some(_), Some(cf))
                        if file.source.as_deref() == Some("curseforge")
                            && file.project_id.as_deref().and_then(|id| id.parse().ok())
                                == Some(cf.project_id) =>
                    {
                        Some(("curseforge", cf.project_id.to_string()))
                    }
                    _ => None,
                };
                if file.installed_project.is_none() {
                    file.installed_project = source.map(|(source, project_id)| InstalledModProject {
                        source: source.to_string(),
                        project_id,
                    });
                }
            }
        }
        // 旧版键会去掉禁用后缀。以记录中的实际名称读取旧文件，计划仍按旧版失效并重建。
        cache.files = cache
            .files
            .into_values()
            .filter(|file| !file.file_name.is_empty())
            .map(|file| (mod_cache_key(&file.file_name), file))
            .collect();
    }
    Some(cache)
}

pub(crate) fn load_cached_installed_projects_by_file(
    game_root: &Path,
    safe_name: &str,
    active_files: &HashSet<String>,
) -> HashMap<String, String> {
    load_verified_mod_projects_by_file(game_root, safe_name, active_files)
        .into_iter()
        .filter_map(|(file, sources)| {
            let (source, project_id) = sources.resolved_project()?;
            let platform = match source {
                "modrinth" => "mr",
                "curseforge" => "cf",
                _ => return None,
            };
            Some((file, format!("{platform}:{project_id}")))
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CachedModReplacement {
    SameProject,
    OtherProject,
}

pub(crate) fn load_cached_mod_replacements_by_file(
    game_root: &Path,
    safe_name: &str,
    active_files: &HashSet<String>,
    source: &str,
    project_id: &str,
) -> HashMap<String, CachedModReplacement> {
    let source = match source {
        "mr" => "modrinth",
        "cf" => "curseforge",
        _ => return HashMap::new(),
    };
    load_verified_mod_projects_by_file(game_root, safe_name, active_files)
        .into_iter()
        .filter_map(|(file, sources)| {
            // 来源尚未唯一确认时，同平台的不同项目仍足以阻止按 Mod ID 替换旧文件。
            let claim = if sources.permits_update(source, project_id) {
                CachedModReplacement::SameProject
            } else if sources.platform_project(source).is_some_and(|known| known != project_id) {
                CachedModReplacement::OtherProject
            } else {
                return None;
            };
            Some((file, claim))
        })
        .collect()
}

fn load_verified_mod_projects_by_file(
    game_root: &Path,
    safe_name: &str,
    active_files: &HashSet<String>,
) -> HashMap<String, DetectedSources> {
    let Some(cache) = load_update_cache_for_read(game_root, safe_name) else {
        return HashMap::new();
    };
    if !(FIRST_VERIFIED_MR_CACHE_VERSION..=UPDATE_CACHE_VERSION).contains(&cache.version) {
        return HashMap::new();
    }
    let mods_dir = version_dir(game_root, safe_name).join("mods");
    let local_base_counts = local_toggle_alias_counts(&mods_dir);
    let by_base = index_cached_toggle_aliases(Some(&cache));
    let mut identities = HashMap::new();
    for rel in active_files {
        let Some(file_name) = rel
            .strip_prefix("mods/")
            .filter(|name| strip_disabled_suffix_case_insensitive(name).is_none())
            .and_then(|name| safe_path_name(name, "文件名").ok())
        else {
            continue;
        };
        let Some(file) = cached_mod_file_by_name(&cache, &by_base, &local_base_counts, &file_name)
        else {
            continue;
        };
        let Some(expected_sha1) = file.sha1.as_deref() else {
            continue;
        };
        let path = mods_dir.join(file_name);
        let Ok(actual_sha1) = crate::downloader::fs::hash_file_sha1(&path) else {
            continue;
        };
        if !actual_sha1.eq_ignore_ascii_case(expected_sha1) {
            continue;
        }

        identities.insert(rel.clone(), detected_sources_from_cache(file));
    }
    identities
}

fn save_update_cache(
    game_root: &Path,
    safe_name: &str,
    cache: &ModUpdateCache,
) -> Result<(), String> {
    let instance_dir = version_dir(game_root, safe_name);
    let identity = instance_directory_identity(&instance_dir)?.ok_or("实例目录已移除")?;
    let path = update_cache_path(game_root, safe_name);
    ensure_managed_path_safe(&path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let data = serde_json::to_value(cache).map_err(|error| error.to_string())?;
    write_owned_update_cache(&path, data, &identity)
}

fn write_owned_update_cache(
    path: &Path,
    mut data: serde_json::Value,
    identity: &InstanceDirectoryIdentity,
) -> Result<(), String> {
    data["instanceIdentity"] = serde_json::to_value(identity).map_err(|error| error.to_string())?;
    let encoded = serde_json::to_vec_pretty(&data).map_err(|error| error.to_string())?;
    write_atomic_store_file(path, &encoded)
}

fn bind_legacy_update_cache_before_retire(
    game_root: &Path,
    safe_name: &str,
    identity: &InstanceDirectoryIdentity,
) -> Result<(), String> {
    let current = update_cache_path(game_root, safe_name);
    let legacy = exact_legacy_instance_sidecar_path(game_root, safe_name, &current)?;
    for path in std::iter::once(current).chain(legacy) {
        ensure_managed_path_safe(&path)?;
        let data = match std::fs::read_to_string(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(error) => return Err(format!("读取待移出实例的 Mod 来源缓存失败: {error}")),
        };
        let Ok(data @ serde_json::Value::Object(_)) = serde_json::from_str(&data) else {
            continue;
        };
        // 旧缓存没有目录标识。先补记归属，再释放实例名称，中断后也不会传给下一个同名实例。
        if data
            .get("instanceIdentity")
            .is_none_or(serde_json::Value::is_null)
        {
            write_owned_update_cache(&path, data, identity)?;
        }
    }
    Ok(())
}

pub(crate) fn load_cached_mrpack_downloads<'a>(
    game_root: &Path,
    safe_name: &str,
    mc_version: &str,
    loader: &str,
    selected: impl IntoIterator<Item = (&'a str, &'a Path)>,
) -> HashMap<String, MrpackDownloadCacheEntry> {
    let selected = selected
        .into_iter()
        .filter_map(|(relative, path)| {
            let (root, file_name) = relative.split_once('/')?;
            root.eq_ignore_ascii_case("mods").then_some((relative, file_name, path))
        })
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return HashMap::new();
    }
    let Some(cache) = load_update_cache_for_read(game_root, safe_name) else {
        return HashMap::new();
    };
    if cache.version != UPDATE_CACHE_VERSION || !cache_runtime_matches(&cache, mc_version, loader) {
        return HashMap::new();
    }
    let mut by_name = HashMap::<String, Vec<(&str, &CachedModFile)>>::new();
    for file in cache.files.values().filter(|file| !file.mrpack_downloads.is_empty()) {
        let file_name = if file.file_name.is_empty() {
            file.rel.rsplit(['/', '\\']).next().unwrap_or_default()
        } else {
            &file.file_name
        };
        if safe_path_name(file_name, "文件名").is_ok() {
            by_name.entry(file_name.to_lowercase()).or_default().push((file_name, file));
        }
    }
    let mut output = HashMap::new();
    for (relative, file_name, path) in selected {
        let Some(candidates) = by_name.get(&file_name.to_lowercase()) else {
            continue;
        };
        let Ok(actual) = crate::downloader::fs::hash_file_sha1(path) else {
            continue;
        };
        let Some((_, file)) = candidates
            .iter()
            .filter(|(_, file)| file.sha1.as_deref().is_some_and(|sha1| sha1.eq_ignore_ascii_case(&actual)))
            .min_by_key(|(cached_name, _)| *cached_name != file_name)
        else {
            continue;
        };
        output.insert(relative.to_string(), MrpackDownloadCacheEntry {
            size: file.size,
            modified_ms: file.modified_ms,
            sha1: actual,
            sha512: file.sha512.clone(),
            fingerprint: file.fingerprint,
            downloads: file.mrpack_downloads.clone(),
        });
    }
    output
}

pub(crate) fn read_mod_update_cache_data(
    game_root: &Path,
    safe_name: &str,
) -> Result<Option<String>, String> {
    let path = update_cache_path(game_root, safe_name);
    ensure_managed_path_safe(&path)?;
    let (data, source_path) = match std::fs::read_to_string(&path) {
        Ok(data) => (data, path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Some(legacy_path) =
                exact_legacy_instance_sidecar_path(game_root, safe_name, &path)?
            else {
                return Ok(None);
            };
            match std::fs::read_to_string(&legacy_path) {
                Ok(data) => (data, legacy_path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(format!("读取旧版 Mod 更新缓存失败: {error}")),
            }
        }
        Err(error) => return Err(format!("读取 Mod 更新缓存失败: {}", error)),
    };
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CacheOwner {
        instance_identity: Option<InstanceDirectoryIdentity>,
    }
    let owner: CacheOwner =
        serde_json::from_str(&data).map_err(|error| format!("解析 Mod 更新缓存失败: {error}"))?;
    let instance_dir = version_dir(game_root, safe_name);
    ensure_managed_path_safe(&instance_dir)?;
    if let Some(expected) = owner.instance_identity {
        let actual = instance_directory_identity(&instance_dir)?;
        if actual.as_ref() != Some(&expected) {
            return Ok(None);
        }
    } else if let (Ok(created), Ok(modified)) = (
        std::fs::metadata(&instance_dir).and_then(|metadata| metadata.created()),
        std::fs::metadata(source_path).and_then(|metadata| metadata.modified()),
    ) {
        // 缓存写入早于当前目录创建时，旧格式也不能证明它属于该实例。
        if modified < created {
            return Ok(None);
        }
    }
    Ok(Some(data))
}

pub(crate) fn exact_legacy_instance_sidecar_path(
    game_root: &Path,
    safe_name: &str,
    current_path: &Path,
) -> Result<Option<PathBuf>, String> {
    let Some(legacy_key) = crate::instance::legacy_instance_storage_key(game_root, safe_name)
    else {
        return Ok(None);
    };
    let legacy_name = format!("{}.json", legacy_key);
    let Some(parent) = current_path.parent().and_then(Path::parent) else {
        return Ok(None);
    };
    let path = parent.join(&legacy_name);
    ensure_managed_path_safe(&path)?;
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("检查旧实例缓存目录失败: {}", error)),
    };
    // launcher-data 可能不区分大小写，必须核对目录项的真实拼写。
    for entry in entries {
        let entry = entry.map_err(|error| format!("检查旧实例缓存文件失败: {}", error))?;
        if entry.file_name() == std::ffi::OsStr::new(&legacy_name) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn update_cache_path(game_root: &Path, safe_name: &str) -> PathBuf {
    game_root
        .join(CACHE_DIR)
        .join(UPDATE_CACHE_SUBDIR)
        .join(format!(
            "{}.json",
            crate::instance::instance_storage_key(game_root, safe_name)
        ))
}

fn files_by_cached_name(files: &[LocalModFile]) -> HashMap<&str, &LocalModFile> {
    let mut by_name = HashMap::with_capacity(files.len());
    for file in files {
        if let Some(previous) = file.cached_file_name.as_deref() {
            by_name.insert(previous, file);
        }
        by_name.insert(file.file_name.as_str(), file);
    }
    by_name
}

fn migrate_toggled_cache_names(cache: &mut ModUpdateCache, files: &[LocalModFile]) {
    let by_name = files_by_cached_name(files);
    for file in files {
        if let Some(previous) = file
            .cached_file_name
            .as_deref()
            .filter(|name| *name != file.file_name)
        {
            if let Some(mut entry) = cache.files.remove(previous) {
                entry.file_name = file.file_name.clone();
                entry.rel = file.rel.clone();
                cache.files.insert(mod_cache_key(&file.file_name), entry);
            }
        }
    }
    for update in &mut cache.updates {
        if let Some(file) = by_name.get(update.file_name.as_str()) {
            update.file_name.clone_from(&file.file_name);
            update.enabled = file.enabled;
        }
    }
}

fn detected_sources_from_cache(file: &CachedModFile) -> DetectedSources {
    let mut sources = DetectedSources::default();
    sources.installed_project = file.installed_project.clone();
    sources.modrinth_miss = file.modrinth_miss;
    sources.curseforge_miss = file.curseforge_miss;
    if let (Some(project_id), Some(version_id)) = (
        file.modrinth_project_id.as_deref(),
        file.modrinth_version_id.as_deref(),
    ) {
        sources.modrinth = Some(ModrinthSource {
            project_id: project_id.to_string(),
            version_id: version_id.to_string(),
        });
    }
    if let (Some(project_id), Some(file_id)) = (file.curseforge_project_id, file.curseforge_file_id)
    {
        sources.curseforge = Some(CurseForgeSource {
            project_id,
            file_id,
        });
    }
    if !sources.is_empty() {
        return sources;
    }

    match (
        file.source.as_deref(),
        file.project_id.as_deref(),
        file.current_id.as_deref(),
    ) {
        (Some("modrinth"), Some(project_id), Some(version_id)) => {
            sources.modrinth = Some(ModrinthSource {
                project_id: project_id.to_string(),
                version_id: version_id.to_string(),
            });
        }
        (Some("curseforge"), Some(project_id), Some(file_id)) => {
            if let (Ok(project_id), Ok(file_id)) = (project_id.parse(), file_id.parse()) {
                sources.curseforge = Some(CurseForgeSource {
                    project_id,
                    file_id,
                });
            }
        }
        _ => {}
    }
    sources
}

fn begin_update_task(key: &str) -> bool {
    update_tasks()
        .lock()
        .map(|mut tasks| tasks.insert(key.to_string()))
        .unwrap_or(false)
}

fn finish_update_task(key: &str) {
    if let Ok(mut tasks) = update_tasks().lock() {
        tasks.remove(key);
    }
}

fn is_update_refreshing(key: &str) -> bool {
    update_tasks()
        .lock()
        .map(|tasks| tasks.contains(key))
        .unwrap_or(false)
}

fn mod_cache_key(file_name: &str) -> String {
    file_name.to_string()
}

fn toggle_base(file_name: &str) -> &str {
    strip_disabled_suffix_case_insensitive(file_name).unwrap_or(file_name)
}

fn strip_disabled_suffix_case_insensitive(file_name: &str) -> Option<&str> {
    const SUFFIX: &str = ".disabled";
    let split_at = file_name.len().checked_sub(SUFFIX.len())?;
    let base = file_name.get(..split_at)?;
    let suffix = file_name.get(split_at..)?;
    (suffix.eq_ignore_ascii_case(SUFFIX) && !base.is_empty()).then_some(base)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    system_time_ms(SystemTime::now())
}

fn new_plan_generation() -> String {
    let sequence = MOD_UPDATE_PLAN_GENERATION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}", now_ms(), sequence)
}

fn system_time_ms(value: SystemTime) -> u64 {
    value
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

fn mod_api_http_client_builder() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .connect_timeout(UPDATE_CONNECT_TIMEOUT)
        .timeout(UPDATE_REQUEST_TIMEOUT)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) oaoi-launcher/1.0")
}

fn mod_api_url(url: &str) -> String {
    url.replace(
        "https://api.modrinth.com",
        "https://mod.mcimirror.top/modrinth",
    )
    .replace(
        "https://api.curseforge.com",
        "https://mod.mcimirror.top/curseforge",
    )
}

fn curseforge_fingerprint_timeout(item_count: usize) -> Duration {
    let groups = ((item_count.max(1) as u64) + 99) / 100;
    let seconds = (10 + groups * 7).clamp(30, 180);
    Duration::from_secs(seconds)
}

fn mod_api_candidates(url: &str, item_count: usize) -> Vec<(String, Duration)> {
    let mirror = mod_api_url(url);
    if mirror == url {
        return vec![(url.to_string(), MOD_API_LONG_TIMEOUT)];
    }
    if url == "https://api.curseforge.com/v1/fingerprints/432" {
        return vec![
            (mirror, curseforge_fingerprint_timeout(item_count)),
            (url.to_string(), MOD_API_SHORT_TIMEOUT),
        ];
    }
    vec![
        (mirror.clone(), MOD_API_SHORT_TIMEOUT),
        (mirror, MOD_API_LONG_TIMEOUT),
        (url.to_string(), MOD_API_SHORT_TIMEOUT),
    ]
}

fn curseforge_mirror_ip_scores() -> &'static Mutex<HashMap<IpAddr, f64>> {
    static SCORES: OnceLock<Mutex<HashMap<IpAddr, f64>>> = OnceLock::new();
    SCORES.get_or_init(|| Mutex::new(HashMap::new()))
}

struct CurseForgeMirrorDnsCache {
    addrs: Vec<SocketAddr>,
    refreshed_at: Instant,
}

fn curseforge_mirror_dns_cache() -> &'static Mutex<Option<CurseForgeMirrorDnsCache>> {
    static CACHE: OnceLock<Mutex<Option<CurseForgeMirrorDnsCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn resolve_curseforge_mirror_addrs() -> Vec<SocketAddr> {
    let Ok(mut cache) = curseforge_mirror_dns_cache().lock() else {
        return resolve_curseforge_mirror_addrs_with(
            resolve_curseforge_mirror_system_addrs,
            resolve_curseforge_mirror_doh_addrs,
        );
    };
    if let Some(cached) = cache.as_ref() {
        if cached.refreshed_at.elapsed() < curseforge_mirror_dns_cache_ttl(&cached.addrs) {
            return cached.addrs.clone();
        }
    }

    let addrs = resolve_curseforge_mirror_addrs_with(
        || {
            let addrs = resolve_curseforge_mirror_system_addrs();
            if !addrs.is_empty() {
                eprintln!(
                    "[mod-update][cf] 镜像系统 DNS 解析完成: host={} addrs=[{}]",
                    CURSEFORGE_MIRROR_HOST,
                    socket_addr_ips_summary(&addrs)
                );
            }
            addrs
        },
        resolve_curseforge_mirror_doh_addrs,
    );
    *cache = Some(CurseForgeMirrorDnsCache {
        addrs: addrs.clone(),
        refreshed_at: Instant::now(),
    });
    addrs
}

fn curseforge_mirror_dns_cache_ttl(addrs: &[SocketAddr]) -> Duration {
    if addrs.is_empty() {
        CURSEFORGE_MIRROR_DNS_FAILURE_CACHE_TTL
    } else {
        CURSEFORGE_MIRROR_DNS_CACHE_TTL
    }
}

fn resolve_curseforge_mirror_addrs_with(
    resolve_system: impl FnOnce() -> Vec<SocketAddr>,
    resolve_doh: impl FnOnce() -> Vec<SocketAddr>,
) -> Vec<SocketAddr> {
    let system_addrs = resolve_system();
    if system_addrs.is_empty() {
        resolve_doh()
    } else {
        system_addrs
    }
}

fn resolve_curseforge_mirror_system_addrs() -> Vec<SocketAddr> {
    let mut addrs = match (CURSEFORGE_MIRROR_HOST, 443).to_socket_addrs() {
        Ok(addrs) => addrs.collect::<Vec<_>>(),
        Err(err) => {
            eprintln!(
                "[mod-update][cf] 镜像系统 DNS 解析失败: host={} error={}",
                CURSEFORGE_MIRROR_HOST, err
            );
            return Vec::new();
        }
    };
    addrs.sort();
    addrs.dedup();
    addrs
}

fn resolve_curseforge_mirror_doh_addrs() -> Vec<SocketAddr> {
    let client = match reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) oaoi-launcher/1.0")
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            eprintln!("[mod-update][cf] 镜像 DoH 客户端创建失败: error={}", err);
            return Vec::new();
        }
    };
    let endpoints = [
        (
            "alidns",
            format!(
                "https://dns.alidns.com/resolve?name={}&type=A",
                CURSEFORGE_MIRROR_HOST
            ),
        ),
        (
            "tencent",
            format!(
                "https://doh.pub/dns-query?name={}&type=A",
                CURSEFORGE_MIRROR_HOST
            ),
        ),
        (
            "cloudflare",
            format!(
                "https://cloudflare-dns.com/dns-query?name={}&type=A",
                CURSEFORGE_MIRROR_HOST
            ),
        ),
        (
            "google",
            format!(
                "https://dns.google/resolve?name={}&type=A",
                CURSEFORGE_MIRROR_HOST
            ),
        ),
    ];
    for (name, url) in endpoints {
        let started = Instant::now();
        let resp = client
            .get(&url)
            .header("Accept", "application/dns-json")
            .send();
        let Ok(mut resp) = resp else {
            let err = resp.err().map(|err| err.to_string()).unwrap_or_default();
            eprintln!(
                "[mod-update][cf] 镜像 DoH 解析失败: provider={} elapsed={}ms error={}",
                name,
                started.elapsed().as_millis(),
                err
            );
            continue;
        };
        if !resp.status().is_success() {
            eprintln!(
                "[mod-update][cf] 镜像 DoH 状态异常: provider={} status={} elapsed={}ms",
                name,
                resp.status(),
                started.elapsed().as_millis()
            );
            continue;
        }
        let expected = resp.content_length();
        let json = read_limited_response_body(&mut resp, expected).and_then(|body| {
            serde_json::from_slice::<serde_json::Value>(&body).map_err(|e| e.to_string())
        });
        let Ok(json) = json else {
            let err = json.err().unwrap_or_default();
            eprintln!(
                "[mod-update][cf] 镜像 DoH 响应解析失败: provider={} elapsed={}ms error={}",
                name,
                started.elapsed().as_millis(),
                err
            );
            continue;
        };
        let mut addrs = doh_answer_addrs(&json);
        addrs.sort();
        addrs.dedup();
        eprintln!(
            "[mod-update][cf] 镜像 DoH 解析完成: provider={} elapsed={}ms addrs=[{}]",
            name,
            started.elapsed().as_millis(),
            socket_addr_ips_summary(&addrs)
        );
        if !addrs.is_empty() {
            return addrs;
        }
    }
    Vec::new()
}

fn doh_answer_addrs(json: &serde_json::Value) -> Vec<SocketAddr> {
    json["Answer"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"].as_u64() == Some(1))
        .filter_map(|item| item["data"].as_str())
        .filter_map(|value| value.parse::<IpAddr>().ok())
        .map(|ip| SocketAddr::new(ip, 443))
        .collect()
}

fn socket_addr_ips_summary(addrs: &[SocketAddr]) -> String {
    addrs
        .iter()
        .map(|addr| addr.ip().to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn select_curseforge_mirror_addr() -> Option<SocketAddr> {
    let addrs = resolve_curseforge_mirror_addrs();
    if addrs.is_empty() {
        return None;
    }
    let mut scores = curseforge_mirror_ip_scores().lock().ok()?;
    let selected = addrs
        .iter()
        .copied()
        .max_by(|left, right| {
            let left_score = *scores.get(&left.ip()).unwrap_or(&0.0);
            let right_score = *scores.get(&right.ip()).unwrap_or(&0.0);
            left_score
                .partial_cmp(&right_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(addrs[0]);
    let entry = scores.entry(selected.ip()).or_insert(0.0);
    *entry -= 0.01;
    let summary = addrs
        .iter()
        .map(|addr| {
            format!(
                "{}:{:.3}",
                addr.ip(),
                scores.get(&addr.ip()).copied().unwrap_or(0.0)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    eprintln!(
        "[mod-update][cf] 镜像 IP 选择: host={} selected={} candidates=[{}]",
        CURSEFORGE_MIRROR_HOST,
        selected.ip(),
        summary
    );
    Some(selected)
}

fn record_curseforge_mirror_addr(addr: Option<SocketAddr>, result: f64, reason: &str) {
    let Some(addr) = addr else {
        return;
    };
    let Ok(mut scores) = curseforge_mirror_ip_scores().lock() else {
        return;
    };
    let score = scores.entry(addr.ip()).or_insert(0.0);
    *score = *score * 0.5 + result * 0.5;
    eprintln!(
        "[mod-update][cf] 镜像 IP 评分: ip={} score={:.3} reason={}",
        addr.ip(),
        *score,
        reason
    );
}

fn build_curseforge_mirror_client(addr: SocketAddr) -> Result<reqwest::blocking::Client, String> {
    mod_api_http_client_builder()
        .resolve(CURSEFORGE_MIRROR_HOST, addr)
        .build()
        .map_err(|err| err.to_string())
}

fn is_curseforge_api_mirror(url: &str) -> bool {
    url.starts_with("https://mod.mcimirror.top/curseforge/")
}

fn should_log_curseforge_api(curseforge_key: bool, url: &str) -> bool {
    curseforge_key || url.contains("curseforge")
}

fn mod_api_candidate_kind(url: &str) -> &'static str {
    if is_curseforge_api_mirror(url) {
        "镜像"
    } else if url.starts_with("https://api.curseforge.com/") {
        "官方"
    } else {
        "普通"
    }
}

fn mod_api_body_items(body: &serde_json::Value) -> usize {
    ["fingerprints", "fileIds", "modIds", "hashes"]
        .iter()
        .find_map(|key| {
            body.get(*key)
                .and_then(|value| value.as_array())
                .map(|items| items.len())
        })
        .unwrap_or_default()
}

fn response_header_value(resp: &reqwest::blocking::Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn response_header_summary(resp: &reqwest::blocking::Response) -> String {
    format!(
        "content-type={} content-encoding={} content-length={} transfer-encoding={} connection={}",
        response_header_value(resp, "content-type"),
        response_header_value(resp, "content-encoding"),
        response_header_value(resp, "content-length"),
        response_header_value(resp, "transfer-encoding"),
        response_header_value(resp, "connection")
    )
}

fn body_preview(body: &[u8]) -> String {
    let end = body.len().min(300);
    String::from_utf8_lossy(&body[..end])
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

fn read_limited_response_body<R: Read>(
    reader: &mut R,
    expected: Option<u64>,
) -> Result<Vec<u8>, String> {
    read_response_body_with_limit(reader, expected, MAX_MOD_API_RESPONSE_BYTES)
}

fn read_response_body_with_limit<R: Read>(
    reader: &mut R,
    expected: Option<u64>,
    limit: usize,
) -> Result<Vec<u8>, String> {
    if expected.is_some_and(|size| size > limit as u64) {
        return Err(format!("响应体超过 {} 字节限制", limit));
    }
    let capacity = expected
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or_default()
        .min(limit);
    let mut body = Vec::with_capacity(capacity);
    let mut buffer = [0u8; 81920];
    loop {
        let size = reader
            .read(&mut buffer)
            .map_err(|error| format!("读取响应体失败: {}", error))?;
        if size == 0 {
            break;
        }
        if body.len().saturating_add(size) > limit {
            return Err(format!("响应体超过 {} 字节限制", limit));
        }
        body.extend_from_slice(&buffer[..size]);
    }
    Ok(body)
}

fn mod_api_read_json_body(
    mut resp: reqwest::blocking::Response,
    candidate_kind: &str,
    candidate: &str,
    started: Instant,
    header_summary: &str,
    log_cf: bool,
) -> Option<serde_json::Value> {
    let expected = resp.content_length();
    let body = match read_limited_response_body(&mut resp, expected) {
        Ok(body) => body,
        Err(err) => {
            if log_cf {
                eprintln!(
                    "[mod-update][cf] {}接口响应体下载失败: url={} expected={} elapsed={}ms headers=[{}] error={}",
                    candidate_kind,
                    candidate,
                    expected.map(|value| value.to_string()).unwrap_or_else(|| "-".to_string()),
                    started.elapsed().as_millis(),
                    header_summary,
                    err
                );
            }
            return None;
        }
    };
    if log_cf {
        eprintln!(
            "[mod-update][cf] {}接口响应体下载完成: url={} expected={} downloaded={} elapsed={}ms",
            candidate_kind,
            candidate,
            expected
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            body.len(),
            started.elapsed().as_millis()
        );
    }
    match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(json) => Some(json),
        Err(err) => {
            if log_cf {
                eprintln!(
                    "[mod-update][cf] {}接口 JSON 解析失败: url={} downloaded={} elapsed={}ms preview={} error={}",
                    candidate_kind,
                    candidate,
                    body.len(),
                    started.elapsed().as_millis(),
                    body_preview(&body),
                    err
                );
            }
            None
        }
    }
}

fn mod_api_post_json_prefer_non_empty_array(
    http: &reqwest::blocking::Client,
    url: &str,
    body: &serde_json::Value,
    curseforge_key: bool,
    array_path: &[&str],
    required_ids: Option<&[u32]>,
    validate: &impl Fn(u32, &serde_json::Value) -> bool,
) -> Option<serde_json::Value> {
    mod_api_post_json_candidates(
        http, url, body, curseforge_key, array_path, required_ids,
        mod_api_candidates(url, mod_api_body_items(body)), validate,
    )
}

fn mod_api_post_json_candidates(
    http: &reqwest::blocking::Client,
    url: &str,
    body: &serde_json::Value,
    curseforge_key: bool,
    array_path: &[&str],
    required_ids: Option<&[u32]>,
    candidates: Vec<(String, Duration)>,
    validate: &impl Fn(u32, &serde_json::Value) -> bool,
) -> Option<serde_json::Value> {
    let mut empty_result = None;
    let mut required_items = HashMap::new();
    let mut received_required_array = false;
    let log_cf = should_log_curseforge_api(curseforge_key, url);
    let request_items = mod_api_body_items(body);
    let array_label = array_path.join(".");
    for (candidate, timeout) in candidates {
        let mut request_body = body.clone();
        if let Some(ids) = required_ids {
            let missing = ids
                .iter()
                .filter(|id| !required_items.contains_key(*id))
                .copied()
                .collect::<Vec<_>>();
            for key in ["modIds", "fileIds"] {
                if request_body.get(key).is_some() {
                    request_body[key] = serde_json::json!(missing);
                    break;
                }
            }
        }
        let candidate_kind = mod_api_candidate_kind(&candidate);
        if log_cf {
            eprintln!(
                "[mod-update][cf] 尝试{}接口: url={} timeout={}s items={}",
                candidate_kind,
                candidate,
                timeout.as_secs(),
                request_items
            );
        }
        let mirror_addr = if is_curseforge_api_mirror(&candidate) {
            select_curseforge_mirror_addr()
        } else {
            None
        };
        let override_client = if let Some(addr) = mirror_addr {
            match build_curseforge_mirror_client(addr) {
                Ok(client) => Some(client),
                Err(err) => {
                    eprintln!(
                        "[mod-update][cf] 镜像 IP 客户端创建失败: ip={} error={}",
                        addr.ip(),
                        err
                    );
                    record_curseforge_mirror_addr(Some(addr), -1.0, "client-build-failed");
                    continue;
                }
            }
        } else {
            None
        };
        let request_http = override_client.as_ref().unwrap_or(http);
        let mut request = request_http
            .post(&candidate)
            .timeout(timeout)
            .header("Accept", "application/json")
            .json(&request_body);
        if curseforge_key {
            request = request
                .version(reqwest::Version::HTTP_11)
                .header("Connection", "close");
        }
        if curseforge_key && !is_curseforge_api_mirror(&candidate) {
            request = request.header("x-api-key", &crate::instance::cf_api_key());
        }
        let started = Instant::now();
        let resp = match request.send() {
            Ok(resp) => resp,
            Err(err) => {
                record_curseforge_mirror_addr(mirror_addr, -1.0, "send-failed");
                if log_cf {
                    eprintln!(
                        "[mod-update][cf] {}接口请求失败: url={} selected_ip={} elapsed={}ms error={}",
                        candidate_kind,
                        candidate,
                        mirror_addr.map(|addr| addr.ip().to_string()).unwrap_or_else(|| "-".to_string()),
                        started.elapsed().as_millis(),
                        err
                    );
                }
                continue;
            }
        };
        let status = resp.status();
        let header_summary = if log_cf {
            Some(response_header_summary(&resp))
        } else {
            None
        };
        if !status.is_success() {
            record_curseforge_mirror_addr(mirror_addr, -0.7, "bad-status");
            if log_cf {
                eprintln!(
                    "[mod-update][cf] {}接口状态异常: url={} status={} selected_ip={} remote={} elapsed={}ms headers=[{}]",
                    candidate_kind,
                    candidate,
                    status,
                    mirror_addr.map(|addr| addr.ip().to_string()).unwrap_or_else(|| "-".to_string()),
                    resp.remote_addr().map(|addr| addr.to_string()).unwrap_or_else(|| "-".to_string()),
                    started.elapsed().as_millis(),
                    header_summary.as_deref().unwrap_or("")
                );
            }
            continue;
        }
        if log_cf {
            eprintln!(
                "[mod-update][cf] {}接口响应头: url={} status={} selected_ip={} remote={} elapsed={}ms headers=[{}]",
                candidate_kind,
                candidate,
                status,
                mirror_addr.map(|addr| addr.ip().to_string()).unwrap_or_else(|| "-".to_string()),
                resp.remote_addr().map(|addr| addr.to_string()).unwrap_or_else(|| "-".to_string()),
                started.elapsed().as_millis(),
                header_summary.as_deref().unwrap_or("")
            );
        }
        let Some(json) = mod_api_read_json_body(
            resp,
            candidate_kind,
            &candidate,
            started,
            header_summary.as_deref().unwrap_or(""),
            log_cf,
        ) else {
            record_curseforge_mirror_addr(mirror_addr, -1.0, "body-or-json-failed");
            continue;
        };
        record_curseforge_mirror_addr(mirror_addr, 0.5, "json-ok");
        let Some(items) = json_array_at_path(&json, array_path) else {
            if log_cf {
                eprintln!(
                    "[mod-update][cf] {}接口缺少字段: url={} path={} elapsed={}ms",
                    candidate_kind,
                    candidate,
                    array_label,
                    started.elapsed().as_millis()
                );
            }
            continue;
        };
        if let Some(ids) = required_ids {
            received_required_array = true;
            if let Some(complete) =
                collect_required_curseforge_items(ids, items, &mut required_items, validate)
            {
                return Some(complete);
            }
            eprintln!(
                "[mod-update][cf] 批量响应不完整，继续补查: received={} requested={}",
                required_items.len(),
                ids.len()
            );
            continue;
        }
        let result_items = items.len();
        if result_items > 0 {
            if log_cf {
                eprintln!(
                    "[mod-update][cf] {}接口命中结果: url={} path={} count={} elapsed={}ms",
                    candidate_kind,
                    candidate,
                    array_label,
                    result_items,
                    started.elapsed().as_millis()
                );
            }
            return Some(json);
        }
        if log_cf {
            eprintln!(
                "[mod-update][cf] {}接口返回空结果: url={} path={} elapsed={}ms",
                candidate_kind,
                candidate,
                array_label,
                started.elapsed().as_millis()
            );
        }
        if empty_result.is_none() {
            empty_result = Some(json);
        }
    }
    if log_cf {
        if empty_result.is_some() {
            eprintln!(
                "[mod-update][cf] 所有候选接口都返回空结果: api={} items={}",
                url, request_items
            );
        } else {
            eprintln!(
                "[mod-update][cf] 所有候选接口都失败: api={} items={}",
                url, request_items
            );
        }
    }
    if let Some(ids) = required_ids {
        received_required_array.then(|| {
            let items = ids
                .iter()
                .filter_map(|id| required_items.remove(id))
                .collect::<Vec<_>>();
            serde_json::json!({ "data": items })
        })
    } else {
        empty_result
    }
}

fn collect_required_curseforge_items(
    required_ids: &[u32],
    items: &[serde_json::Value],
    found: &mut HashMap<u32, serde_json::Value>,
    validate: &impl Fn(u32, &serde_json::Value) -> bool,
) -> Option<serde_json::Value> {
    for item in items {
        if let Some(id) = item["id"].as_u64().and_then(|id| u32::try_from(id).ok()) {
            if required_ids.contains(&id) && validate(id, item) {
                found.entry(id).or_insert_with(|| item.clone());
            }
        }
    }
    let complete = required_ids
        .iter()
        .map(|id| found.get(id).cloned())
        .collect::<Option<Vec<_>>>()?;
    Some(serde_json::json!({ "data": complete }))
}

struct ModrinthBatch<T> {
    matches: HashMap<String, T>,
    checked: HashSet<String>,
}

fn lookup_modrinth_batch<T>(
    http: &reqwest::blocking::Client,
    url: &str,
    body: &serde_json::Value,
    hashes: &[String],
    validate: impl Fn(&str, &serde_json::Value) -> Option<T>,
) -> Option<ModrinthBatch<T>> {
    let mut result = ModrinthBatch { matches: HashMap::new(), checked: HashSet::new() };
    let mut received = hashes.is_empty();
    for (candidate, timeout) in mod_api_candidates(url, hashes.len()) {
        let missing = hashes.iter()
            .filter(|hash| !result.checked.contains(*hash))
            .cloned()
            .collect::<Vec<_>>();
        if missing.is_empty() {
            break;
        }

        let mut request_body = body.clone();
        request_body["hashes"] = serde_json::json!(missing);
        let started = Instant::now();
        let Ok(response) = http.post(&candidate).timeout(timeout)
            .header("Accept", "application/json").json(&request_body).send()
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }

        // 只有官方接口有效响应中确实没有返回的哈希，才算已确认没有匹配。
        let official = candidate == url && response.url().as_str() == url;
        let Some(json) = mod_api_read_json_body(
            response, mod_api_candidate_kind(&candidate), &candidate, started, "", false,
        ) else {
            continue;
        };
        let Some(map) = json.as_object() else {
            continue;
        };
        received = true;
        merge_modrinth_batch(&mut result, &missing, map, official, &validate);
    }
    received.then_some(result)
}

fn merge_modrinth_batch<T>(
    result: &mut ModrinthBatch<T>,
    missing: &[String],
    map: &serde_json::Map<String, serde_json::Value>,
    official: bool,
    validate: &impl Fn(&str, &serde_json::Value) -> Option<T>,
) {
    let requested = missing.iter().map(|hash| hash.to_ascii_lowercase()).collect::<HashSet<_>>();
    let mut by_hash = HashMap::new();
    for (hash, version) in map {
        by_hash.insert(hash.to_ascii_lowercase(), version);
    }
    let confirms_absences = official && by_hash.keys().all(|hash| requested.contains(hash));
    // 镜像的空结果、漏项或畸形数据不能占住请求编号，后续来源只补查这些项。
    for hash in missing {
        match by_hash.get(&hash.to_ascii_lowercase()) {
            Some(version) => {
                if let Some(artifact) = validate(hash, version) {
                    result.matches.insert(hash.clone(), artifact);
                    result.checked.insert(hash.clone());
                }
            }
            None if confirms_absences => {
                result.checked.insert(hash.clone());
            }
            None => {}
        }
    }
}


fn json_array_at_path<'a>(
    json: &'a serde_json::Value,
    path: &[&str],
) -> Option<&'a Vec<serde_json::Value>> {
    let mut current = json;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_array()
}

fn fill_missing_fingerprint_parallel(files: &mut [LocalModFile], indexes: &[usize]) {
    let jobs: Vec<(usize, PathBuf)> = indexes
        .iter()
        .copied()
        .filter(|index| {
            files[*index].fingerprint.is_none()
                || files[*index].sha1.is_none()
                || files[*index].sha512.is_none()
        })
        .map(|index| (index, files[index].path.clone()))
        .collect();
    for batch in jobs.chunks(UPDATE_HASH_CONCURRENCY) {
        let mut handles = Vec::new();
        for (index, path) in batch.iter().cloned() {
            handles.push(std::thread::spawn(move || {
                let (sha1, sha512, fingerprint, _size) =
                    crate::modpack_export::hash_update_candidate(&path).ok()?;
                Some((index, sha1, sha512, fingerprint))
            }));
        }
        for handle in handles {
            let Ok(Some((index, sha1, sha512, fingerprint))) = handle.join() else {
                continue;
            };
            if files[index].sha1.is_none() {
                files[index].sha1 = Some(sha1);
            }
            if files[index].sha512.is_none() {
                files[index].sha512 = Some(sha512);
            }
            files[index].fingerprint = Some(fingerprint);
        }
    }
}

fn refresh_online_mod_data_parallel(
    app_handle: &tauri::AppHandle,
    game_root: &Path,
    name: &str,
    http: &reqwest::blocking::Client,
    files: &mut [LocalModFile],
    changed_only: bool,
    force_missing_recheck: bool,
    should_refresh_sources: bool,
    should_check_updates: bool,
    mc_version: &str,
    loader: &str,
    previous_plans: &[CachedUpdateDownloadPlan],
    expected_instance_identity: &str,
) -> Result<(Vec<CachedUpdateDownloadPlan>, Vec<String>), String> {
    let game_dir_identity = crate::instance::normalized_path_task_key(game_root);
    emit_mod_update_progress(
        app_handle,
        game_root,
        &game_dir_identity,
        expected_instance_identity,
        name,
        mc_version,
        loader,
        "正在检测 Mod 来源和更新...",
    );
    if should_refresh_sources || should_check_updates {
        let indexes: Vec<usize> = (0..files.len()).collect();
        fill_missing_fingerprint_parallel(files, &indexes);
    }

    let lookup_files = files
        .iter()
        .enumerate()
        .map(|(index, file)| SourceLookupFile {
            index,
            file_name: file.file_name.clone(),
            enabled: file.enabled,
            sha1: file.sha1.clone(),
            fingerprint: file.fingerprint,
            modrinth: file.sources.modrinth.clone(),
            curseforge: file.sources.curseforge,
            modrinth_checked: file.modrinth_checked,
            curseforge_checked: file.curseforge_checked,
            changed: file.changed,
        })
        .collect::<Vec<_>>();

    let (tx, rx) = std::sync::mpsc::channel();

    let mr_tx = tx.clone();
    let mr_http = http.clone();
    let mr_files = lookup_files.clone();
    let mr_mc_version = mc_version.to_string();
    let mr_loader = loader.to_string();
    let mr_handle = std::thread::spawn(move || {
        let result = refresh_modrinth_worker(
            mr_files,
            changed_only,
            force_missing_recheck,
            should_refresh_sources,
            should_check_updates,
            mr_tx.clone(),
            |hashes| lookup_modrinth_versions_by_sha1_batch(&mr_http, hashes),
            |files| lookup_modrinth_update_plans(&mr_http, files, &mr_mc_version, &mr_loader),
        );
        let _ = mr_tx.send(OnlineRefreshEvent::Done);
        result
    });

    let cf_tx = tx.clone();
    let cf_http = http.clone();
    let cf_files = lookup_files;
    let cf_mc_version = mc_version.to_string();
    let cf_loader = loader.to_string();
    let cf_handle = std::thread::spawn(move || {
        let result = refresh_curseforge_worker(
            &cf_http,
            cf_files,
            changed_only,
            force_missing_recheck,
            should_refresh_sources,
            should_check_updates,
            &cf_mc_version,
            &cf_loader,
            cf_tx.clone(),
        );
        let _ = cf_tx.send(OnlineRefreshEvent::Done);
        result
    });
    drop(tx);

    let mut plans = Vec::new();
    let mut done_count = 0;
    let mut last_progress = Instant::now();
    while done_count < 2 {
        let Ok(event) = rx.recv() else {
            break;
        };
        match event {
            OnlineRefreshEvent::Done => {
                done_count += 1;
            }
            event => {
                let changed = apply_online_refresh_event(files, event, &mut plans);
                if changed && last_progress.elapsed() >= Duration::from_millis(400) {
                    emit_mod_update_progress(
                        app_handle,
                        game_root,
                        &game_dir_identity,
                        expected_instance_identity,
                        name,
                        mc_version,
                        loader,
                        "正在合并 Mod 更新结果...",
                    );
                    last_progress = Instant::now();
                }
            }
        }
    }

    let mr_result = mr_handle
        .join()
        .map_err(|_| "Modrinth 更新查询线程异常退出".to_string())
        .and_then(|result| result);
    let cf_result = cf_handle
        .join()
        .map_err(|_| "CurseForge 更新查询线程异常退出".to_string())
        .and_then(|result| result);
    finish_online_refresh(mr_result, cf_result, plans, files, previous_plans)
}

#[derive(Default)]
struct ProviderUpdateRefresh {
    warnings: Vec<String>,
    incomplete_sources: bool,
    incomplete_updates: bool,
    confirmed_updates: HashSet<String>,
}

#[derive(Default)]
struct ProviderUpdateLookup {
    plans: Vec<UpdateLookupPlan>,
    warnings: Vec<String>,
    confirmed: HashSet<String>,
}

impl ProviderUpdateRefresh {
    fn failed(error: String) -> Self {
        Self {
            warnings: vec![error],
            incomplete_sources: true,
            incomplete_updates: true,
            confirmed_updates: HashSet::new(),
        }
    }
}

fn finish_online_refresh(
    mr_result: Result<ProviderUpdateRefresh, String>,
    cf_result: Result<ProviderUpdateRefresh, String>,
    mut plans: Vec<UpdateLookupPlan>,
    files: &[LocalModFile],
    previous_plans: &[CachedUpdateDownloadPlan],
) -> Result<(Vec<CachedUpdateDownloadPlan>, Vec<String>), String> {
    let mut mr = mr_result.unwrap_or_else(ProviderUpdateRefresh::failed);
    let mut cf = cf_result.unwrap_or_else(ProviderUpdateRefresh::failed);
    let mut warnings = std::mem::take(&mut cf.warnings);
    warnings.append(&mut mr.warnings);
    let by_name = files.iter().map(|file| (file.file_name.as_str(), file)).collect::<HashMap<_, _>>();
    let mut ambiguous = HashSet::new();
    plans.retain(|plan| {
        let Some(file) = by_name.get(plan.update.file_name.as_str()) else {
            return false;
        };
        if file.sources.installed_project.is_none()
            && file.sources.modrinth.is_some()
            && file.sources.curseforge.is_some()
        {
            ambiguous.insert(file.file_name.as_str());
        }
        file.sources.permits_update(&plan.source, &plan.source_project_id)
    });
    if !ambiguous.is_empty() {
        warnings.push(format!("{} 个 Mod 同时匹配两个平台，来源未确认，已跳过自动更新", ambiguous.len()));
    }
    dedupe_update_lookup_plans(&mut plans);
    let mut plans: Vec<_> = plans.into_iter().map(cached_update_download_plan).collect();
    if mr.incomplete_updates || cf.incomplete_updates {
        retain_previous_update_plans(
            &mut plans,
            files,
            previous_plans,
            &mr,
            &cf,
        );
    }
    if plans.is_empty()
        && mr.confirmed_updates.is_empty()
        && cf.confirmed_updates.is_empty()
        && (mr.incomplete_sources || cf.incomplete_sources || mr.incomplete_updates || cf.incomplete_updates)
    {
        return Err(warnings.join("。"));
    }
    Ok((plans, warnings))
}

fn retain_previous_update_plans(
    plans: &mut Vec<CachedUpdateDownloadPlan>,
    files: &[LocalModFile],
    previous_plans: &[CachedUpdateDownloadPlan],
    mr: &ProviderUpdateRefresh,
    cf: &ProviderUpdateRefresh,
) {
    let by_name = files_by_cached_name(files);
    let mut published: HashSet<_> = plans.iter().map(|plan| plan.key.clone()).collect();
    for previous in previous_plans {
        let Some(file) = by_name
            .get(previous.key.as_str())
            .filter(|file| !file.changed)
        else {
            continue;
        };
        if !file.sources.permits_update(&previous.source, &previous.source_project_id) {
            continue;
        }
        // 一个平台漏项不影响其它已确认文件，旧计划只能补未完成的查询。
        let current_source_matches = match previous.source.as_str() {
            "modrinth" if mr.incomplete_updates && !mr.confirmed_updates.contains(&file.file_name) => {
                file.sources.modrinth.as_ref().is_some_and(|source| {
                    source.project_id == previous.source_project_id
                        && source.version_id == previous.update.current_id
                })
            }
            "curseforge" if cf.incomplete_updates && !cf.confirmed_updates.contains(&file.file_name) => {
                file.sources.curseforge.is_some_and(|source| {
                    source.project_id.to_string() == previous.source_project_id
                        && source.file_id.to_string() == previous.update.current_id
                })
            }
            _ => false,
        };
        if current_source_matches && published.insert(mod_cache_key(&file.file_name)) {
            let mut retained = previous.clone();
            retained.key = mod_cache_key(&file.file_name);
            retained.update.file_name = file.file_name.clone();
            retained.update.display_name = display_name_from_file(&file.file_name);
            retained.update.enabled = file.enabled;
            plans.push(retained);
        }
    }
}

fn apply_online_refresh_event(
    files: &mut [LocalModFile],
    event: OnlineRefreshEvent,
    plans: &mut Vec<UpdateLookupPlan>,
) -> bool {
    match event {
        OnlineRefreshEvent::ModrinthLookup {
            index,
            source,
            downloads,
        } => {
            if let Some(file) = files.get_mut(index) {
                file.modrinth_checked = true;
                if let Some(source) = source {
                    file.sources.modrinth = Some(source);
                    file.sources.modrinth_miss = SourceLookupMiss::Unconfirmed;
                } else {
                    file.sources.modrinth_miss = SourceLookupMiss::NotFound;
                }
                if !downloads.is_empty() {
                    file.mrpack_source = Some("modrinth".to_string());
                    file.mrpack_downloads = downloads;
                }
                return true;
            }
            false
        }
        OnlineRefreshEvent::CurseForgeLookup {
            index,
            source,
            downloads,
            miss,
        } => {
            if let Some(file) = files.get_mut(index) {
                file.curseforge_checked = true;
                file.sources.curseforge_miss = miss;
                if let Some(source) = source {
                    file.sources.curseforge = Some(source);
                }
                if file.sources.modrinth.is_none()
                    && file.mrpack_downloads.is_empty()
                    && !downloads.is_empty()
                {
                    file.mrpack_source = Some("curseforge".to_string());
                    file.mrpack_downloads = downloads;
                }
                return true;
            }
            false
        }
        OnlineRefreshEvent::UpdatePlan(plan) => {
            plans.push(plan);
            true
        }
        OnlineRefreshEvent::Done => false,
    }
}

fn emit_mod_update_progress(
    app_handle: &tauri::AppHandle,
    game_root: &Path,
    game_dir_identity: &str,
    expected_instance_identity: &str,
    name: &str,
    mc_version: &str,
    loader: &str,
    message: &str,
) {
    // 只有终态传整份列表，进度事件不触发重复哈希或序列化整包。
    let _ = app_handle.emit(
        "mod-update-cache",
        ModUpdateCacheEvent {
            game_dir: game_root.to_string_lossy().to_string(),
            game_dir_identity: game_dir_identity.to_string(),
            instance_identity: expected_instance_identity.to_string(),
            name: name.to_string(),
            mc_version: mc_version.to_string(),
            loader: loader.to_string(),
            status: "working".to_string(),
            view: None,
            message: message.to_string(),
        },
    );
}

fn refresh_modrinth_worker(
    mut files: Vec<SourceLookupFile>,
    changed_only: bool,
    force_missing_recheck: bool,
    should_refresh_sources: bool,
    should_check_updates: bool,
    tx: std::sync::mpsc::Sender<OnlineRefreshEvent>,
    lookup_sources: impl FnOnce(&[String]) -> Option<ModrinthBatch<ModrinthVersionMatch>>,
    lookup_updates: impl FnOnce(&[SourceLookupFile]) -> Result<ProviderUpdateLookup, String>,
) -> Result<ProviderUpdateRefresh, String> {
    let mut result = ProviderUpdateRefresh::default();
    if should_refresh_sources {
        let candidates = files
            .iter()
            .filter(|file| !changed_only || file.changed)
            .filter(|file| file.modrinth.is_none())
            .filter(|file| force_missing_recheck || !file.modrinth_checked)
            .filter_map(|file| file.sha1.as_ref().map(|sha1| (file.index, sha1.clone())))
            .collect::<Vec<_>>();
        let hashes = candidates
            .iter()
            .map(|(_, sha1)| sha1.clone())
            .collect::<Vec<_>>();
        if let Some(batch) = lookup_sources(&hashes) {
            let mut unresolved = 0;
            for (index, sha1) in candidates {
                if !batch.checked.contains(&sha1) {
                    unresolved += 1;
                    continue;
                }
                let mut source = None;
                let mut downloads = Vec::new();
                if let Some(version) = batch.matches.get(&sha1) {
                    let next_source = ModrinthSource {
                        project_id: version.project_id.clone(),
                        version_id: version.version_id.clone(),
                    };
                    if let Some(file) = files.get_mut(index) {
                        file.modrinth = Some(next_source.clone());
                    }
                    source = Some(next_source);
                    downloads = version.downloads.clone();
                }
                if tx
                    .send(OnlineRefreshEvent::ModrinthLookup {
                        index,
                        source,
                        downloads,
                    })
                    .is_err()
                {
                    return Err("Modrinth 查询结果接收端已关闭".to_string());
                }
            }
            if unresolved > 0 {
                result.incomplete_sources = true;
                result.warnings.push(format!("Modrinth 尚未确认 {unresolved} 个文件的来源"));
            }
        } else {
            result.incomplete_sources = true;
            result.warnings.push("Modrinth 来源查询失败".to_string());
        }
    }
    if should_check_updates {
        match lookup_updates(&files) {
            Ok(lookup) => {
                result.incomplete_updates = !lookup.warnings.is_empty();
                result.confirmed_updates = lookup.confirmed;
                result.warnings.extend(lookup.warnings);
                for plan in lookup.plans {
                    if tx.send(OnlineRefreshEvent::UpdatePlan(plan)).is_err() {
                        return Err("Modrinth 查询结果接收端已关闭".to_string());
                    }
                }
            }
            Err(error) => {
                result.incomplete_updates = true;
                result.warnings.push(error);
            }
        }
    }
    Ok(result)
}

fn refresh_curseforge_worker(
    http: &reqwest::blocking::Client,
    mut files: Vec<SourceLookupFile>,
    changed_only: bool,
    force_missing_recheck: bool,
    should_refresh_sources: bool,
    should_check_updates: bool,
    mc_version: &str,
    loader: &str,
    tx: std::sync::mpsc::Sender<OnlineRefreshEvent>,
) -> Result<ProviderUpdateRefresh, String> {
    let mut result = ProviderUpdateRefresh::default();
    if should_refresh_sources {
        let candidates = files
            .iter()
            .filter(|file| !changed_only || file.changed)
            .filter(|file| file.curseforge.is_none())
            .filter(|file| force_missing_recheck || !file.curseforge_checked)
            .filter_map(|file| {
                Some(HashedModFile {
                    index: file.index,
                    sha1: file.sha1.clone()?,
                    fingerprint: file.fingerprint,
                })
            })
            .collect::<Vec<_>>();
        if let Some(lookup) = lookup_curseforge_mods_by_fingerprints_fast(http, &candidates) {
            let mut missing = 0usize;
            let mut ambiguous = 0usize;
            for item in candidates {
                if !lookup.checked_hashes.contains(&item.sha1) {
                    missing += 1;
                    continue;
                }
                let mut source = None;
                let mut downloads = Vec::new();
                let miss = if lookup.ambiguous_hashes.contains(&item.sha1) {
                    ambiguous += 1;
                    SourceLookupMiss::Ambiguous
                } else if lookup.matches.contains_key(&item.sha1) {
                    SourceLookupMiss::Unconfirmed
                } else {
                    SourceLookupMiss::NotFound
                };
                if let Some(matched) = lookup.matches.get(&item.sha1) {
                    let next_source = CurseForgeSource {
                        project_id: matched.project_id,
                        file_id: matched.file_id,
                    };
                    if let Some(file) = files.get_mut(item.index) {
                        file.curseforge = Some(next_source);
                    }
                    source = Some(next_source);
                    downloads = matched.downloads.clone();
                }
                if tx
                    .send(OnlineRefreshEvent::CurseForgeLookup {
                        index: item.index,
                        source,
                        downloads,
                        miss,
                    })
                    .is_err()
                {
                    return Err("CurseForge 查询结果接收端已关闭".to_string());
                }
            }
            if missing > 0 {
                result.incomplete_sources = true;
                result
                    .warnings
                    .push(format!("CurseForge 未能确认 {} 个文件的来源", missing));
            }
            if ambiguous > 0 {
                result.warnings.push(format!(
                    "CurseForge 有 {} 个文件匹配多个项目，已跳过自动选择项目",
                    ambiguous
                ));
            }
        } else {
            result.incomplete_sources = true;
            result
                .warnings
                .push("CurseForge 文件来源查询失败".to_string());
        }
    }
    if should_check_updates {
        match lookup_curseforge_update_plans(http, &files, mc_version, loader) {
            Ok(lookup) => {
                result.incomplete_updates = !lookup.warnings.is_empty();
                result.confirmed_updates = lookup.confirmed;
                result.warnings.extend(lookup.warnings);
                for plan in lookup.plans {
                    if tx.send(OnlineRefreshEvent::UpdatePlan(plan)).is_err() {
                        return Err("CurseForge 查询结果接收端已关闭".to_string());
                    }
                }
            }
            Err(error) => {
                result.incomplete_updates = true;
                result.warnings.push(error);
            }
        }
    }
    Ok(result)
}

fn lookup_modrinth_update_plans(
    http: &reqwest::blocking::Client,
    files: &[SourceLookupFile],
    mc_version: &str,
    loader: &str,
) -> Result<ProviderUpdateLookup, String> {
    let mut by_hash: HashMap<String, Vec<&SourceLookupFile>> = HashMap::new();
    for file in files {
        if file.modrinth.is_none() {
            continue;
        }
        if let Some(sha1) = file.sha1.as_deref() {
            by_hash.entry(sha1.to_string()).or_default().push(file);
        }
    }
    let (batch, warnings) =
        lookup_modrinth_update_downloads(http, &by_hash, mc_version, loader)?;
    let mut result = ProviderUpdateLookup { warnings, ..Default::default() };
    for hash in &batch.checked {
        if !batch.matches.contains_key(hash) {
            result.confirmed.extend(by_hash[hash].iter().map(|file| file.file_name.clone()));
        }
    }
    let mut mismatched_projects = 0;
    for (hash, latest) in batch.matches {
        let Some(matched_files) = by_hash.get(&hash) else {
            continue;
        };
        for file in matched_files {
            let Some(source) = file.modrinth.as_ref() else {
                continue;
            };
            if latest.project_id.as_deref() != Some(source.project_id.as_str()) {
                mismatched_projects += 1;
                continue;
            }
            result.confirmed.insert(file.file_name.clone());
            if latest.info.version_id == source.version_id
                || latest.sha1.as_deref() == file.sha1.as_deref()
            {
                continue;
            }
            let update = update_info(
                &file.file_name,
                file.enabled,
                "modrinth",
                &source.project_id,
                &source.version_id,
                latest.info.clone(),
            );
            result.plans.push(UpdateLookupPlan {
                update,
                downloads: mod_update_download_candidates(latest.downloads.clone(), latest.sha1.as_deref()),
                sha1: latest.sha1.clone(),
                curseforge_file_id: None,
                curseforge_file_name: None,
                source_project_id: source.project_id.clone(),
                source_version_id: latest.info.version_id.clone(),
                source: "modrinth".to_string(),
                published_at: latest.published_at.clone(),
            });
        }
    }
    if mismatched_projects > 0 {
        result.warnings.push(format!(
            "已忽略 {} 条不属于当前项目的 Modrinth 更新",
            mismatched_projects
        ));
    }
    Ok(result)
}

fn lookup_modrinth_update_downloads(
    http: &reqwest::blocking::Client,
    files_by_hash: &HashMap<String, Vec<&SourceLookupFile>>,
    mc_version: &str,
    loader: &str,
) -> Result<(ModrinthBatch<VersionDownloadInfo>, Vec<String>), String> {
    let hashes = files_by_hash.keys().cloned().collect::<Vec<_>>();
    let body = modrinth_update_request_body(&hashes, mc_version, loader);
    let batch = lookup_modrinth_batch(
        http,
        "https://api.modrinth.com/v2/version_files/update",
        &body,
        &hashes,
        |hash, version| {
            let project = version["project_id"].as_str()?;
            let matches_project = files_by_hash.get(hash)?.iter().any(|file| {
                file.modrinth.as_ref().is_some_and(|source| source.project_id == project)
            });
            if !matches_project {
                return None;
            }
            parse_modrinth_update_entry(version, loader, mc_version)
        },
    ).ok_or("Modrinth 更新查询失败，已保留上次更新缓存")?;
    let unresolved = hashes.len().saturating_sub(batch.checked.len());
    let warnings = (unresolved > 0)
        .then(|| format!("Modrinth 尚未确认 {unresolved} 个文件的兼容更新"))
        .into_iter().collect();
    Ok((batch, warnings))
}

fn modrinth_update_request_body(
    hashes: &[String],
    mc_version: &str,
    loader: &str,
) -> serde_json::Value {
    let mut body = serde_json::json!({"hashes": hashes, "algorithm": "sha1"});
    if !mc_version.trim().is_empty() {
        body["game_versions"] = serde_json::json!([mc_version]);
    }
    if !loader.trim().is_empty() && !loader.eq_ignore_ascii_case("vanilla") {
        body["loaders"] = serde_json::json!(crate::mod_download::compatible_mod_loaders(
            loader, mc_version
        ));
    }
    body
}

fn parse_modrinth_update_entry(
    version: &serde_json::Value,
    loader: &str,
    mc_version: &str,
) -> Option<VersionDownloadInfo> {
    let compatible =
        crate::mod_download::modrinth_version_matches_loader(version, loader, "mod", mc_version)
            && crate::mod_download::modrinth_version_matches_game(version, mc_version);
    if !compatible {
        return None;
    }
    modrinth_version_to_download_info(version, loader, mc_version)
}

#[cfg(test)]
fn parse_modrinth_update_downloads(
    json: Option<serde_json::Value>,
    loader: &str,
    mc_version: &str,
) -> Result<(HashMap<String, VersionDownloadInfo>, Vec<String>), String> {
    let json = json.ok_or("Modrinth 更新查询失败，已保留上次更新缓存")?;
    let map = json.as_object().ok_or("Modrinth 更新响应格式无效")?;
    let mut out = HashMap::new();
    let mut rejected = 0;
    for (hash, version) in map {
        let candidate = parse_modrinth_update_entry(version, loader, mc_version);
        if let Some(candidate) = candidate {
            out.insert(hash.to_string(), candidate);
        } else {
            rejected += 1;
        }
    }
    let mut warnings = Vec::new();
    if rejected > 0 {
        let message = format!(
            "Modrinth 返回了 {} 条版本不兼容或文件信息无效的更新",
            rejected
        );
        if out.is_empty() {
            return Err(message);
        }
        warnings.push(message);
    }
    Ok((out, warnings))
}

fn lookup_curseforge_update_plans(
    http: &reqwest::blocking::Client,
    files: &[SourceLookupFile],
    mc_version: &str,
    loader: &str,
) -> Result<ProviderUpdateLookup, String> {
    let mut project_ids = HashSet::new();
    for file in files {
        if let Some(source) = file.curseforge.as_ref() {
            project_ids.insert(source.project_id);
        }
    }
    if project_ids.is_empty() {
        return Ok(ProviderUpdateLookup::default());
    }
    let ids = project_ids.into_iter().collect::<Vec<_>>();
    let projects = lookup_curseforge_projects_batch(http, &ids)?;
    let mut result = ProviderUpdateLookup::default();
    if let Some(warning) = curseforge_missing_ids("项目", &ids, &projects) {
        result.warnings.push(warning);
    }
    let mut update_file_ids: HashMap<u32, Vec<&SourceLookupFile>> = HashMap::new();
    for file in files {
        let Some(source) = file.curseforge.as_ref() else {
            continue;
        };
        let Some(project) = projects.get(&source.project_id) else {
            continue;
        };
        let Some(indexes) = project["latestFilesIndexes"].as_array() else {
            continue;
        };
        let latest = indexes
            .iter()
            .filter(|item| curseforge_index_matches(item, mc_version, loader))
            .filter_map(|item| {
                let id = item["fileId"]
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())?;
                Some(id)
            })
            .max();
        let Some(latest_file_id) = latest.filter(|id| *id > source.file_id) else {
            result.confirmed.insert(file.file_name.clone());
            continue;
        };
        update_file_ids
            .entry(latest_file_id)
            .or_default()
            .push(file);
    }
    if update_file_ids.is_empty() {
        return Ok(result);
    }
    let file_ids = update_file_ids.keys().copied().collect::<Vec<_>>();
    let latest_files = match lookup_curseforge_files_chunk(
        http, &file_ids, &update_file_ids, mc_version, loader,
    ) {
        Ok(files) => files,
        Err(error) => {
            result.warnings.push(error);
            return Ok(result);
        }
    };
    if let Some(warning) = curseforge_missing_ids("更新文件", &file_ids, &latest_files) {
        result.warnings.push(warning);
    }
    let (plans, mismatched_projects) =
        build_curseforge_update_plans(update_file_ids, &latest_files, &mut result.confirmed);
    if mismatched_projects > 0 {
        result.warnings.push(format!(
            "已忽略 {} 条不属于当前项目的 CurseForge 更新",
            mismatched_projects
        ));
    }
    result.plans = plans;
    Ok(result)
}

fn build_curseforge_update_plans(
    update_file_ids: HashMap<u32, Vec<&SourceLookupFile>>,
    latest_files: &HashMap<u32, VersionDownloadInfo>,
    confirmed: &mut HashSet<String>,
) -> (Vec<UpdateLookupPlan>, usize) {
    let mut plans = Vec::new();
    let mut mismatched_projects = 0;
    for (file_id, matched_files) in update_file_ids {
        let Some(latest) = latest_files.get(&file_id) else {
            continue;
        };
        for file in matched_files {
            let Some(source) = file.curseforge.as_ref() else {
                continue;
            };
            let project_id = source.project_id.to_string();
            // 最终文件的项目归属必须与原 Mod 一致，不能只相信项目索引中的文件 ID。
            if latest.project_id.as_deref() != Some(project_id.as_str()) {
                mismatched_projects += 1;
                continue;
            }
            confirmed.insert(file.file_name.clone());
            if latest.sha1.as_deref() == file.sha1.as_deref() {
                continue;
            }
            let update = update_info(
                &file.file_name,
                file.enabled,
                "curseforge",
                &format!("cf_{project_id}"),
                &source.file_id.to_string(),
                latest.info.clone(),
            );
            plans.push(UpdateLookupPlan {
                update,
                downloads: latest.downloads.clone(),
                sha1: latest.sha1.clone(),
                curseforge_file_id: Some(file_id),
                curseforge_file_name: Some(latest.info.file_name.clone()),
                source_project_id: project_id,
                source_version_id: latest.info.version_id.clone(),
                source: "curseforge".to_string(),
                published_at: latest.published_at.clone(),
            });
        }
    }
    (plans, mismatched_projects)
}

fn curseforge_missing_ids<T>(kind: &str, ids: &[u32], found: &HashMap<u32, T>) -> Option<String> {
    let mut missing = ids
        .iter()
        .filter(|id| !found.contains_key(*id))
        .copied()
        .collect::<Vec<_>>();
    missing.sort_unstable();
    (!missing.is_empty()).then(|| {
        let ids = missing.iter().map(u32::to_string).collect::<Vec<_>>();
        format!("CurseForge 未能确认{} ID {}", kind, ids.join("、"))
    })
}

fn lookup_curseforge_files_chunk(
    http: &reqwest::blocking::Client,
    file_ids: &[u32],
    files_by_id: &HashMap<u32, Vec<&SourceLookupFile>>,
    mc_version: &str,
    loader: &str,
) -> Result<HashMap<u32, VersionDownloadInfo>, String> {
    let mut out = HashMap::new();
    let body = serde_json::json!({ "fileIds": file_ids });
    let json = mod_api_post_json_prefer_non_empty_array(
        http,
        "https://api.curseforge.com/v1/mods/files",
        &body,
        true,
        &["data"],
        Some(file_ids),
        &|id, item| {
            files_by_id.get(&id).is_some_and(|files| files.iter().any(|file| {
                file.curseforge.as_ref().is_some_and(|source| {
                    item["modId"].as_u64() == Some(u64::from(source.project_id))
                })
            })) && curseforge_file_to_download_info(item, mc_version, loader).is_some()
        },
    );
    let items = parse_curseforge_update_items(json)?;
    for item in items {
        let Some(file_id) = item["id"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
        else {
            continue;
        };
        let Some(info) = curseforge_file_to_download_info(&item, mc_version, loader) else {
            continue;
        };
        out.insert(file_id, info);
    }
    Ok(out)
}

fn merge_update_lookup_plan(
    by_file: &mut HashMap<String, UpdateLookupPlan>,
    plan: UpdateLookupPlan,
) {
    let key = mod_cache_key(&plan.update.file_name);
    match by_file.get_mut(&key) {
        Some(existing) => {
            let existing_update = existing.update.clone();
            let incoming_update = plan.update.clone();
            let mut selected = if prefer_update_lookup_plan(existing, &plan) {
                existing.clone()
            } else {
                plan
            };
            merge_update_links(&mut selected.update, &existing_update);
            merge_update_links(&mut selected.update, &incoming_update);
            *existing = selected;
        }
        None => {
            by_file.insert(key, plan);
        }
    }
}

fn prefer_update_lookup_plan(existing: &UpdateLookupPlan, candidate: &UpdateLookupPlan) -> bool {
    let existing_time = if existing.published_at.is_empty() {
        existing.update.date.as_str()
    } else {
        existing.published_at.as_str()
    };
    let candidate_time = if candidate.published_at.is_empty() {
        candidate.update.date.as_str()
    } else {
        candidate.published_at.as_str()
    };
    if existing_time != candidate_time {
        return existing_time > candidate_time;
    }
    if existing.sha1.is_some() != candidate.sha1.is_some() {
        return existing.sha1.is_some();
    }
    let existing_rank = update_source_rank(&existing.source);
    let candidate_rank = update_source_rank(&candidate.source);
    if existing_rank != candidate_rank {
        return existing_rank > candidate_rank;
    }
    compare_version_ids(&existing.source_version_id, &candidate.source_version_id)
        != std::cmp::Ordering::Less
}

fn update_source_rank(source: &str) -> u8 {
    match source {
        "modrinth" => 2,
        "curseforge" => 1,
        _ => 0,
    }
}

fn compare_version_ids(existing: &str, candidate: &str) -> std::cmp::Ordering {
    match (existing.parse::<u64>(), candidate.parse::<u64>()) {
        (Ok(existing), Ok(candidate)) => existing.cmp(&candidate),
        _ => existing.cmp(candidate),
    }
}

fn merge_update_links(target: &mut ModUpdateInfo, other: &ModUpdateInfo) {
    if target.mr_url.is_empty() && !other.mr_url.is_empty() {
        target.mr_url = other.mr_url.clone();
    }
    if target.cf_url.is_empty() && !other.cf_url.is_empty() {
        target.cf_url = other.cf_url.clone();
    }
}

fn dedupe_update_lookup_plans(plans: &mut Vec<UpdateLookupPlan>) {
    let mut by_file: HashMap<String, UpdateLookupPlan> = HashMap::new();
    for plan in plans.drain(..) {
        merge_update_lookup_plan(&mut by_file, plan);
    }
    plans.extend(by_file.into_values());
    plans.sort_by(|a, b| {
        a.update
            .display_name
            .to_lowercase()
            .cmp(&b.update.display_name.to_lowercase())
    });
}

fn cached_update_download_plan(plan: UpdateLookupPlan) -> CachedUpdateDownloadPlan {
    CachedUpdateDownloadPlan {
        key: mod_cache_key(&plan.update.file_name),
        update: plan.update,
        downloads: plan.downloads,
        sha1: plan.sha1,
        curseforge_file_id: plan.curseforge_file_id,
        curseforge_file_name: plan.curseforge_file_name,
        source_project_id: plan.source_project_id,
        source_version_id: plan.source_version_id,
        source: plan.source,
        published_at: plan.published_at,
        checked_at_ms: now_ms(),
    }
}

fn lookup_curseforge_projects_batch(
    http: &reqwest::blocking::Client,
    ids: &[u32],
) -> Result<HashMap<u32, serde_json::Value>, String> {
    let mut projects = HashMap::new();
    let ids = unique_u32(ids);
    if ids.is_empty() {
        return Ok(projects);
    }
    for (project_id, item) in lookup_curseforge_projects_chunk(http, ids)? {
        projects.insert(project_id, item);
    }
    Ok(projects)
}

fn lookup_curseforge_projects_chunk(
    http: &reqwest::blocking::Client,
    mod_ids: Vec<u32>,
) -> Result<Vec<(u32, serde_json::Value)>, String> {
    let body = serde_json::json!({ "modIds": mod_ids, "filterPcOnly": true });
    let json = mod_api_post_json_prefer_non_empty_array(
        http,
        "https://api.curseforge.com/v1/mods",
        &body,
        true,
        &["data"],
        Some(&mod_ids),
        &|_, project| project["latestFilesIndexes"].as_array().is_some_and(|indexes| {
            indexes.iter().all(|index| {
                index["fileId"].as_u64().is_some_and(|id| id != 0 && u32::try_from(id).is_ok())
                    && index["gameVersion"].as_str().is_some_and(|version| !version.trim().is_empty())
                    && index.get("modLoader").is_none_or(|loader| loader.is_null() || loader.is_u64())
            })
        }),
    );
    let items = parse_curseforge_update_items(json)?;
    let mut out = Vec::new();
    for item in items {
        if let Some(project_id) = item["id"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
        {
            if item["latestFilesIndexes"].is_array() {
                out.push((project_id, item));
            }
        }
    }
    Ok(out)
}

fn parse_curseforge_update_items(
    json: Option<serde_json::Value>,
) -> Result<Vec<serde_json::Value>, String> {
    let mut json = json.ok_or("CurseForge 更新查询失败")?;
    let items = json
        .get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("CurseForge 更新响应格式无效")?;
    Ok(std::mem::take(items))
}

fn modrinth_version_to_info(
    version: &serde_json::Value,
    preferred_loader: &str,
) -> Option<OnlineModVersionInfo> {
    let files = version["files"].as_array()?;
    let file = files
        .iter()
        .find(|item| item["primary"].as_bool() == Some(true))
        .or_else(|| files.first())?;
    let loaders = json_string_array(&version["loaders"]);
    let game_versions = json_string_array(&version["game_versions"]);
    let selected_loader = if !preferred_loader.is_empty()
        && preferred_loader != "vanilla"
        && loaders
            .iter()
            .any(|item| item.eq_ignore_ascii_case(preferred_loader))
    {
        preferred_loader.to_string()
    } else {
        loaders.first().cloned().unwrap_or_default()
    };
    Some(OnlineModVersionInfo {
        version_id: version["id"].as_str().filter(|id| !id.trim().is_empty())?.to_string(),
        version_name: version["version_number"]
            .as_str()
            .unwrap_or("未命名版本")
            .to_string(),
        mc_versions: game_versions.join(", "),
        mc_version: game_versions.first().cloned().unwrap_or_default(),
        loaders: loaders.join(", "),
        loader: selected_loader,
        file_name: file["filename"].as_str().unwrap_or("").to_string(),
        file_size: file["size"].as_u64().unwrap_or(0),
        date: version["date_published"]
            .as_str()
            .map(short_date)
            .unwrap_or_default(),
        source: "modrinth".to_string(),
    })
}

fn modrinth_version_to_download_info(
    version: &serde_json::Value,
    preferred_loader: &str,
    mc_version: &str,
) -> Option<VersionDownloadInfo> {
    let files = version["files"].as_array()?;
    let file = files
        .iter()
        .find(|item| item["primary"].as_bool() == Some(true))
        .or_else(|| files.first())?;
    let info = modrinth_version_to_info(version, preferred_loader)?;
    if !is_mod_update_archive(
        &info.file_name,
        crate::mod_analyzer::legacy_forge_accepts_zip(preferred_loader, mc_version),
    ) {
        return None;
    }
    safe_path_name(&info.file_name, "Modrinth 更新文件名").ok()?;
    let project_id = version["project_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())?;
    let url = reqwest::Url::parse(file["url"].as_str()?).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let sha1 = file["hashes"]["sha1"].as_str()
        .filter(|hash| hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_string);
    if sha1.is_none() && !crate::downloader::request::is_platform_cdn_url(&url) {
        return None;
    }
    Some(VersionDownloadInfo {
        info,
        project_id: Some(project_id.to_string()),
        downloads: vec![url.to_string()],
        sha1,
        published_at: version["date_published"].as_str().unwrap_or("").to_string(),
    })
}

fn curseforge_file_to_download_info(
    file: &serde_json::Value,
    mc_version: &str,
    loader: &str,
) -> Option<VersionDownloadInfo> {
    let file_id = file["id"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|id| *id != 0)?;
    let project_id = file["modId"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|id| *id != 0)?;
    let file_name = file["fileName"]
        .as_str()
        .or_else(|| file["file_name"].as_str())
        .unwrap_or("")
        .to_string();
    if !is_mod_update_archive(
        &file_name,
        crate::mod_analyzer::legacy_forge_accepts_zip(loader, mc_version),
    )
        || !crate::mod_download::curseforge_file_matches_instance(file, mc_version, loader, "mod")
    {
        return None;
    }
    safe_path_name(&file_name, "CurseForge 更新文件名").ok()?;
    let game_versions = json_string_array(&file["gameVersions"]);
    let api_download_url = file["downloadUrl"].as_str().unwrap_or("");
    let downloads = curseforge_mrpack_download_candidates(file_id, &file_name, api_download_url);
    let sha1 = crate::modpack_sources::sha1_from_curseforge_hashes(&file["hashes"]);
    Some(VersionDownloadInfo {
        project_id: Some(project_id.to_string()),
        info: OnlineModVersionInfo {
            version_id: file_id.to_string(),
            version_name: file["displayName"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(&file_name)
                .to_string(),
            mc_versions: game_versions.join(", "),
            mc_version: game_versions.first().cloned().unwrap_or_default(),
            loaders: String::new(),
            loader: String::new(),
            file_name,
            file_size: file["fileLength"].as_u64().unwrap_or(0),
            date: file["fileDate"]
                .as_str()
                .map(short_date)
                .unwrap_or_default(),
            source: "curseforge".to_string(),
        },
        downloads,
        sha1,
        published_at: file["fileDate"].as_str().unwrap_or("").to_string(),
    })
}

fn json_string_array(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .filter(|item| !item.trim().is_empty())
                .map(|item| item.trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn short_date(value: &str) -> String {
    value.chars().take(10).collect()
}

fn curseforge_index_matches(item: &serde_json::Value, mc_version: &str, loader: &str) -> bool {
    if !mc_version.trim().is_empty()
        && item["gameVersion"]
            .as_str()
            .is_some_and(|value| value != mc_version)
    {
        return false;
    }
    crate::mod_download::compatible_mod_loaders(loader, mc_version)
        .iter()
        .filter_map(|candidate| curseforge_loader_type(candidate))
        .any(|expected| item["modLoader"].as_u64() == Some(expected))
}

fn curseforge_loader_type(loader: &str) -> Option<u64> {
    match loader.to_ascii_lowercase().as_str() {
        "forge" => Some(1),
        "fabric" => Some(4),
        "quilt" => Some(5),
        "neoforge" => Some(6),
        _ => None,
    }
}

fn update_info(
    file_name: &str,
    enabled: bool,
    source: &str,
    project_id: &str,
    current_id: &str,
    latest: OnlineModVersionInfo,
) -> ModUpdateInfo {
    ModUpdateInfo {
        file_name: file_name.to_string(),
        display_name: display_name_from_file(file_name),
        enabled,
        source: source.to_string(),
        project_id: project_id.to_string(),
        current_id: current_id.to_string(),
        latest_version_id: latest.version_id,
        latest_version_name: latest.version_name,
        latest_file_name: latest.file_name,
        mc_versions: latest.mc_versions,
        loaders: latest.loaders,
        date: latest.date,
        file_size: latest.file_size,
        mr_url: if source == "modrinth" {
            format!("https://modrinth.com/mod/{}", project_id)
        } else {
            String::new()
        },
        cf_url: if source == "curseforge" {
            project_id
                .strip_prefix("cf_")
                .map(|id| format!("https://www.curseforge.com/projects/{}", id))
                .unwrap_or_default()
        } else {
            String::new()
        },
    }
}

fn dedupe_update_entries(updates: &mut Vec<ModUpdateInfo>) {
    let mut by_file: HashMap<String, ModUpdateInfo> = HashMap::new();
    for update in updates.drain(..) {
        let key = mod_cache_key(&update.file_name);
        if let Some(existing) = by_file.get_mut(&key) {
            let existing_update = existing.clone();
            let incoming_update = update.clone();
            let mut selected = if prefer_update(&existing_update, &incoming_update) {
                existing_update
            } else {
                update
            };
            merge_update_links(&mut selected, existing);
            merge_update_links(&mut selected, &incoming_update);
            *existing = selected;
        } else {
            by_file.insert(key, update);
        }
    }
    updates.extend(by_file.into_values());
}

fn sort_update_entries(updates: &mut Vec<ModUpdateInfo>) {
    dedupe_update_entries(updates);
    updates.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
    });
}

fn prefer_update(existing: &ModUpdateInfo, candidate: &ModUpdateInfo) -> bool {
    if !existing.date.is_empty() && candidate.date.is_empty() {
        return true;
    }
    if !candidate.date.is_empty() && existing.date.is_empty() {
        return false;
    }
    if !existing.date.is_empty() && !candidate.date.is_empty() && existing.date != candidate.date {
        return existing.date >= candidate.date;
    }
    let existing_rank = update_source_rank(&existing.source);
    let candidate_rank = update_source_rank(&candidate.source);
    if existing_rank != candidate_rank {
        return existing_rank > candidate_rank;
    }
    compare_version_ids(&existing.latest_version_id, &candidate.latest_version_id)
        != std::cmp::Ordering::Less
}

fn lookup_modrinth_versions_by_sha1_batch(
    http: &reqwest::blocking::Client,
    hashes: &[String],
) -> Option<ModrinthBatch<ModrinthVersionMatch>> {
    let hashes = unique_strings(hashes);
    let body = serde_json::json!({"hashes": hashes, "algorithm": "sha1"});
    lookup_modrinth_batch(
        http, "https://api.modrinth.com/v2/version_files", &body, &hashes, parse_modrinth_source,
    )
}

fn parse_modrinth_source(hash: &str, version: &serde_json::Value) -> Option<ModrinthVersionMatch> {
    let project_id = version["project_id"].as_str().filter(|id| !id.trim().is_empty())?;
    let version_id = version["id"].as_str().filter(|id| !id.trim().is_empty())?;
    let mut matched = false;
    let mut downloads = Vec::new();
    for file in version["files"].as_array()? {
        if file["hashes"]["sha1"].as_str().is_some_and(|actual| actual.eq_ignore_ascii_case(hash)) {
            matched = true;
            if let Some(url) = file["url"].as_str() {
                push_unique_mrpack_url(&mut downloads, url.to_string());
            }
        }
    }
    matched.then(|| ModrinthVersionMatch {
        project_id: project_id.to_string(),
        version_id: version_id.to_string(),
        downloads,
    })
}

fn lookup_curseforge_mods_by_fingerprints_fast(
    http: &reqwest::blocking::Client,
    candidates: &[HashedModFile],
) -> Option<CurseForgeFingerprintLookupResult> {
    const URL: &str = "https://api.curseforge.com/v1/fingerprints/432";
    let mut matches_by_sha: HashMap<String, Vec<CurseForgeFingerprintMatch>> = HashMap::new();
    let mut checked_hashes = HashSet::new();
    let mut endpoints = mod_api_candidates(URL, candidates.len());
    // 官方面向所有项目，先查官方，避免镜像只返回部分项目时掩盖歧义。
    endpoints.sort_by_key(|(url, _)| is_curseforge_api_mirror(url));
    let mut received = false;
    for endpoint in endpoints {
        let remaining = candidates.iter().filter_map(|item| {
            item.fingerprint.filter(|_| !checked_hashes.contains(&item.sha1))
        }).collect::<Vec<_>>();
        if remaining.is_empty() {
            received = true;
            break;
        }
        let fingerprints = unique_u32(&remaining);
        let body = serde_json::json!({ "fingerprints": fingerprints });
        let official = !is_curseforge_api_mirror(&endpoint.0);
        if let Some(json) = mod_api_post_json_candidates(
            http, URL, &body, true, &["data", "exactMatches"], None, vec![endpoint], &|_, _| true,
        ) {
            received = true;
            collect_curseforge_fingerprint_matches(
                &json, candidates, &fingerprints, &mut matches_by_sha, &mut checked_hashes, official,
            );
        }
    }
    if !received {
        return None;
    }

    let mut out = HashMap::new();
    let mut ambiguous_hashes = HashSet::new();
    for (sha1, matches) in matches_by_sha {
        // 不同项目可以发布相同字节，文件 ID 只用于在同一项目内选择。
        match select_unique_curseforge_project(matches) {
            Ok(Some(item)) => {
                out.insert(sha1, item);
            }
            Ok(None) => {}
            Err(()) => {
                ambiguous_hashes.insert(sha1);
            }
        }
    }
    eprintln!(
        "[mod-update][cf] 指纹查询完成: fingerprints={} matches={}",
        checked_hashes.len(),
        out.len()
    );
    Some(CurseForgeFingerprintLookupResult {
        matches: out,
        ambiguous_hashes,
        checked_hashes,
    })
}

fn select_unique_curseforge_project(
    matches: Vec<CurseForgeFingerprintMatch>,
) -> Result<Option<CurseForgeFingerprintMatch>, ()> {
    let Some(first) = matches.first() else {
        return Ok(None);
    };
    if matches
        .iter()
        .any(|item| item.project_id != first.project_id)
    {
        return Err(());
    }
    Ok(matches.into_iter().max_by_key(|item| item.file_id))
}

fn collect_curseforge_fingerprint_matches(
    json: &serde_json::Value,
    candidates: &[HashedModFile],
    fingerprints: &[u32],
    out: &mut HashMap<String, Vec<CurseForgeFingerprintMatch>>,
    checked_hashes: &mut HashSet<String>,
    official: bool,
) {
    let Some(matches) = json["data"]["exactMatches"].as_array() else {
        return;
    };
    let requested: HashSet<_> = fingerprints.iter().copied().collect();
    let unmatched: HashSet<_> = json["data"]["unmatchedFingerprints"]
        .as_array().into_iter().flatten()
        .filter_map(|value| value.as_u64().and_then(|value| u32::try_from(value).ok()))
        .filter(|fingerprint| requested.contains(fingerprint))
        .collect();
    let by_sha = candidates.iter().filter_map(|item| {
        item.fingerprint.filter(|fingerprint| requested.contains(fingerprint))
            .map(|fingerprint| (item.sha1.as_str(), fingerprint))
    }).collect::<HashMap<_, _>>();
    // 只记录明确未匹配或经 SHA-1 核验的结果。
    if official {
        checked_hashes.extend(by_sha.iter().filter(|(_, fingerprint)| unmatched.contains(fingerprint)).map(|(sha1, _)| (*sha1).to_string()));
    }
    for item in matches {
        let file = &item["file"];
        // 指纹只用于查询候选，项目关系必须由平台摘要与本地内容匹配。
        let Some(sha1) = crate::modpack_sources::sha1_from_curseforge_hashes(&file["hashes"])
        else {
            continue;
        };
        let Some(&expected) = by_sha.get(sha1.as_str()) else { continue };
        if file["fileFingerprint"].as_u64().is_some_and(|value| value != u64::from(expected)) {
            continue;
        }
        if let Some((project_id, file_id)) =
            crate::modpack_sources::curseforge_fingerprint_file_ids(item)
        {
            let file_name = file["fileName"]
                .as_str()
                .or_else(|| file["file_name"].as_str())
                .unwrap_or("");
            let api_download_url = file["downloadUrl"].as_str().unwrap_or("");
            let downloads =
                curseforge_mrpack_download_candidates(file_id, file_name, api_download_url);
            checked_hashes.insert(sha1.clone());
            out.entry(sha1)
                .or_default()
                .push(CurseForgeFingerprintMatch {
                    project_id,
                    file_id,
                    downloads,
                });
        }
    }
}

fn is_mod_file(path: &Path, allow_zip: bool) -> bool {
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return false;
    };
    let archive_name = toggle_base(name);
    crate::mod_analyzer::is_mod_archive_name(archive_name, allow_zip)
        && (!crate::mod_analyzer::is_zip_archive_name(archive_name)
            || crate::mod_analyzer::is_legacy_forge_zip_mod(path).unwrap_or(false))
}

fn display_name_from_file(file_name: &str) -> String {
    let base = toggle_base(file_name);
    base.strip_suffix(".jar").or_else(|| base.strip_suffix(".zip")).unwrap_or(base).to_string()
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn 中文长路径的数据文件可以新建并原子更新() {
        let directory = crate::windows_paths::test_support::LongPathDirectory::new("mod-store");
        let target = directory.path.join("中文事务.json");
        for value in ["初次事务记录", "更新后的事务记录"] {
            super::write_atomic_store_file(&target, value.as_bytes()).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), value);
            assert_eq!(std::fs::read_dir(&directory.path).unwrap().count(), 1);
        }
    }

    use super::{
        apply_prepared_mod_update, apply_prepared_mod_updates, begin_online_mod_transaction,
        build_mod_update_download_request, cached_file_identity_matches,
        commit_online_mod_transaction, curseforge_mirror_dns_cache_ttl,
        list_mod_update_rollbacks_blocking,
        load_cached_installed_projects_by_file, load_mod_update_rollback_store, mod_cache_key,
        mod_update_rollback_path, prepare_online_mod_replacement, prepare_single_mod_update,
        prepare_staged_mod_update, read_response_body_with_limit,
        recover_uncommitted_mod_update_transaction, remove_invalid_mod_update_rollback_records,
        replace_downloaded_file_with_backup, resolve_curseforge_mirror_addrs_with,
        rollback_online_mod_transaction, save_mod_update_rollback_record,
        save_mod_update_rollback_records, save_update_cache, system_time_ms,
        with_mod_update_rollback_store, CachedModFile, ModRollbackSwap, ModUpdateCache,
        ModUpdateInfo, ModUpdateRollbackRecord, ModUpdateTransactionEntry,
        ModUpdateTransactionState, UpdateDownloadPlan, CURSEFORGE_MIRROR_DNS_CACHE_TTL,
        CURSEFORGE_MIRROR_DNS_FAILURE_CACHE_TTL, MOD_UPDATE_STORE_TMP_COUNTER,
        UPDATE_CACHE_VERSION,
    };
    use std::collections::{HashMap, HashSet};
    use std::io::Cursor;
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering;

    #[test]
    fn 相同sha跨curseforge项目时拒绝猜测归属() {
        let matched = |project_id, file_id| super::CurseForgeFingerprintMatch {
            project_id,
            file_id,
            downloads: Vec::new(),
        };
        assert!(
            super::select_unique_curseforge_project(vec![matched(1, 10), matched(2, 20)]).is_err()
        );
        let selected =
            super::select_unique_curseforge_project(vec![matched(1, 10), matched(1, 20)])
                .unwrap()
                .unwrap();
        assert_eq!((selected.project_id, selected.file_id), (1, 20));
    }

    #[cfg(windows)]
    #[test]
    fn 崩溃后清理私有mod下载并保留运行中与普通文件() {
        let fixture = crate::windows_paths::test_support::LongPathDirectory::new("mod-staging");
        let mods = fixture.path.join("mods");
        let abandoned_dir = mods.join(".oaoi-mod-update-4294967295");
        std::fs::create_dir_all(&abandoned_dir).unwrap();
        let abandoned_update = abandoned_dir.join("actual.jar.download");
        let unknown = abandoned_dir.join("keep.txt");
        let old_stage = mods.join(".oaoi-online-4294967295-11.part");
        let live_stage = mods.join(format!(".oaoi-online-{}-11.part", std::process::id()));
        let ordinary = mods.join("user.jar");
        for path in [
            &abandoned_update,
            &unknown,
            &old_stage,
            &live_stage,
            &ordinary,
        ] {
            std::fs::write(path, b"fixture").unwrap();
        }
        super::clean_abandoned_mod_downloads(&fixture.path);
        assert!(!old_stage.exists());
        assert!(!abandoned_update.exists());
        for path in [&unknown, &live_stage, &ordinary] {
            assert!(path.is_file(), "{}", path.display());
        }
    }

    fn test_root(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "oaoi-{}-{}-{}",
            name,
            std::process::id(),
            MOD_UPDATE_STORE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[cfg(windows)]
    fn create_mod_test_junction(link: &std::path::Path, target: &std::path::Path) {
        use std::os::windows::process::CommandExt;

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
    }

    #[cfg(windows)]
    fn cleanup_mod_junction_test(root: &std::path::Path, link: &std::path::Path) {
        let resolved = root.canonicalize().unwrap();
        assert_eq!(
            resolved.parent(),
            Some(std::env::temp_dir().canonicalize().unwrap().as_path())
        );
        assert!(resolved
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("oaoi-"));
        assert!(link.starts_with(root));
        std::fs::remove_dir(link).unwrap();
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows联接不能列出清理回档或更新实例外mod() {
        for redirected in ["versions", "instance", "mods"] {
            let root = test_root("mod-update-junction");
            let game_root = root.join("game").join(".minecraft");
            let game_dir = game_root.to_string_lossy().to_string();
            let name = "联接测试实例";
            let instance = crate::instance::version_dir(&game_root, name);
            let outside = root.join("outside");
            let (link, external_mods) = match redirected {
                "versions" => (
                    instance.parent().unwrap().to_path_buf(),
                    outside.join(name).join("mods"),
                ),
                "instance" => (instance.clone(), outside.join("mods")),
                _ => (instance.join("mods"), outside.clone()),
            };
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&external_mods).unwrap();
            let backup = external_mods.join("外部模组.jar.oaoi-old");
            let current = external_mods.join("外部新版.jar");
            std::fs::write(&backup, b"outside old").unwrap();
            std::fs::write(&current, b"outside new").unwrap();
            create_mod_test_junction(&link, &outside);

            let identity = super::instance_directory_token(&instance).ok().flatten().unwrap_or_default();
            assert!(super::list_old_mod_backups_blocking(&game_dir, name, &identity).is_err());
            assert!(super::delete_old_mod_backups_blocking(
                &game_dir, name, &identity, vec![super::OldModBackupSelection {
                    file_name: "外部模组.jar.oaoi-old".to_string(),
                    file_identity: super::regular_file_token(&backup).unwrap().unwrap(),
                }],
            ).is_err());
            assert!(list_mod_update_rollbacks_blocking(&game_dir, name, &identity).is_err());
            assert!(super::rollback_mod_updates_blocking(&game_dir, name, &identity, Vec::new(), None).is_err());
            assert!(super::update_mods_from_cache_blocking(
                &game_dir,
                name,
                "1.21.1",
                "fabric",
                vec!["外部新版.jar".into()],
                "",
                Vec::new(),
                &identity,
                None,
                None,
            )
            .is_err());
            assert!(
                super::read_mod_update_cache_view(&game_dir, name, "1.21.1", "fabric", &identity).is_err()
            );
            assert!(begin_online_mod_transaction(&game_root, name).is_err());
            assert_eq!(std::fs::read(&backup).unwrap(), b"outside old");
            assert_eq!(std::fs::read(&current).unwrap(), b"outside new");
            assert_eq!(std::fs::read_dir(&external_mods).unwrap().count(), 2);
            assert!(!game_root.join(super::CACHE_DIR).exists());
            cleanup_mod_junction_test(&root, &link);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows联接入口必须在创建mods目录之前拒绝操作() {
        for redirected in ["versions", "instance"] {
            let root = test_root("mod-update-create-junction");
            let game_root = root.join("game").join(".minecraft");
            let game_dir = game_root.to_string_lossy().to_string();
            let name = "创建测试实例";
            let instance = crate::instance::version_dir(&game_root, name);
            let outside = root.join("outside");
            let link = if redirected == "versions" {
                instance.parent().unwrap().to_path_buf()
            } else {
                instance.clone()
            };
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            create_mod_test_junction(&link, &outside);
            assert!(super::update_mods_from_cache_blocking(
                &game_dir,
                name,
                "1.21.1",
                "fabric",
                vec!["mod.jar".into()],
                "",
                Vec::new(),
                "stale",
                None,
                None,
            )
            .is_err());
            assert!(super::rollback_mod_updates_blocking(&game_dir, name, "", Vec::new(), None).is_err());
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
            assert!(!game_root.join(super::CACHE_DIR).exists());
            cleanup_mod_junction_test(&root, &link);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows联接存储目录不能恢复或写入外部记录() {
        for redirected in [
            super::CACHE_DIR,
            super::UPDATE_ROLLBACK_SUBDIR,
            super::UPDATE_CACHE_SUBDIR,
            super::INSTANCE_DELETE_STATE_SUBDIR,
        ] {
            let root = test_root("mod-update-store-junction");
            let game_root = root.join("game").join(".minecraft");
            let game_dir = game_root.to_string_lossy().to_string();
            let name = "记录测试实例";
            let instance = crate::instance::version_dir(&game_root, name);
            let mods = instance.join("mods");
            let outside = root.join("outside");
            let link = if redirected == super::CACHE_DIR {
                game_root.join(super::CACHE_DIR)
            } else {
                game_root.join(super::CACHE_DIR).join(redirected)
            };
            std::fs::create_dir_all(&mods).unwrap();
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            let marker = outside.join("keep.txt");
            std::fs::write(&marker, b"outside record").unwrap();
            let backup = mods.join("mod.jar.oaoi-old");
            std::fs::write(&backup, b"old mod").unwrap();
            let staged = super::staged_instance_mod_state_path(&game_root, name);
            let redirected_staged = if let Ok(relative) = staged.strip_prefix(&link) {
                outside.join(relative)
            } else {
                staged
            };
            std::fs::create_dir_all(redirected_staged.parent().unwrap()).unwrap();
            let staged_data = serde_json::to_vec(&super::InstanceDeletionModState {
                format: super::INSTANCE_DELETE_STATE_FORMAT.to_string(),
                identity: super::instance_directory_identity(&instance).unwrap(),
                instance_name: None,
                rollback_data: serde_json::to_vec(&super::empty_mod_update_rollback_store())
                    .unwrap(),
            })
            .unwrap();
            std::fs::write(&redirected_staged, &staged_data).unwrap();
            let outside_entries = std::fs::read_dir(&outside).unwrap().count();
            create_mod_test_junction(&link, &outside);

            let identity = test_instance_token(&game_root, name);
            assert!(super::delete_old_mod_backups_blocking(&game_dir, name, &identity, Vec::new()).is_err());
            assert!(recover_uncommitted_mod_update_transaction(&game_root, name, &mods).is_err());
            assert!(load_mod_update_rollback_store(&game_root, name).is_err());
            assert!(begin_online_mod_transaction(&game_root, name).is_err());
            if [super::CACHE_DIR, super::UPDATE_ROLLBACK_SUBDIR].contains(&redirected) {
                assert!(super::save_mod_update_rollback_store_unlocked(
                    &game_root,
                    name,
                    &super::empty_mod_update_rollback_store()
                )
                .is_err());
            }
            if [super::CACHE_DIR, super::UPDATE_CACHE_SUBDIR].contains(&redirected) {
                assert!(save_update_cache(&game_root, name, &ModUpdateCache::default()).is_err());
            }
            assert_eq!(std::fs::read(&backup).unwrap(), b"old mod");
            assert_eq!(std::fs::read(&marker).unwrap(), b"outside record");
            assert_eq!(std::fs::read(&redirected_staged).unwrap(), staged_data);
            assert_eq!(
                std::fs::read_dir(&outside).unwrap().count(),
                outside_entries
            );
            cleanup_mod_junction_test(&root, &link);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows事务恢复和提交不能跟随替换后的mods联接() {
        let root = test_root("mod-update-recovery-junction");
        let game_root = root.join("game").join(".minecraft");
        let name = "恢复测试实例";
        let mods = crate::instance::version_dir(&game_root, name).join("mods");
        let outside = root.join("outside");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let old = mods.join("old.jar");
        let staged = mods.join("new.jar");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        let sha1 = crate::downloader::fs::hash_file_sha1(&staged).unwrap();
        let transaction = begin_online_mod_transaction(&game_root, name).unwrap();
        let backup = prepare_online_mod_replacement(
            &game_root,
            name,
            &transaction,
            &old,
            &old,
            &sha1,
            false,
        )
        .unwrap();
        std::fs::rename(&old, &backup).unwrap();
        std::fs::rename(&staged, &old).unwrap();
        let store = mod_update_rollback_path(&game_root, name);
        let store_bytes = std::fs::read(&store).unwrap();
        let outside_backup = outside.join(backup.file_name().unwrap());
        let outside_current = outside.join("old.jar");
        std::fs::write(&outside_backup, b"old").unwrap();
        std::fs::write(&outside_current, b"new").unwrap();
        std::fs::rename(&mods, mods.with_file_name("original-mods")).unwrap();
        create_mod_test_junction(&mods, &outside);

        assert!(recover_uncommitted_mod_update_transaction(&game_root, name, &mods).is_err());
        assert!(commit_online_mod_transaction(&game_root, name, &transaction).is_err());
        assert_eq!(std::fs::read(&store).unwrap(), store_bytes);
        assert_eq!(std::fs::read(&outside_backup).unwrap(), b"old");
        assert_eq!(std::fs::read(&outside_current).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 2);
        cleanup_mod_junction_test(&root, &mods);
    }

    fn test_update(old_file_name: &str, new_file_name: &str) -> ModUpdateInfo {
        ModUpdateInfo {
            file_name: old_file_name.to_string(),
            display_name: "测试 Mod".to_string(),
            enabled: true,
            source: "modrinth".to_string(),
            project_id: "project".to_string(),
            current_id: "old".to_string(),
            latest_version_id: "new".to_string(),
            latest_version_name: "new".to_string(),
            latest_file_name: new_file_name.to_string(),
            mc_versions: "1.21.1".to_string(),
            loaders: "fabric".to_string(),
            date: String::new(),
            file_size: 1,
            mr_url: String::new(),
            cf_url: String::new(),
        }
    }

    #[test]
    fn 更新目标名称保留全角空白且只切换禁用后缀() {
        let mut update = test_update("old.jar", "\u{3000}new.jar");
        assert_eq!(
            super::target_update_file_name(&update, &update.latest_file_name),
            "\u{3000}new.jar"
        );
        update.enabled = false;
        assert_eq!(
            super::target_update_file_name(&update, "\u{3000}new.jar.disabled"),
            "\u{3000}new.jar.disabled"
        );
    }

    fn test_cached_update_plan(file_name: &str) -> super::CachedUpdateDownloadPlan {
        super::cached_update_download_plan(super::UpdateLookupPlan {
            update: test_update(file_name, &format!("new-{}", file_name)),
            downloads: vec!["https://example.invalid/new.jar".to_string()],
            sha1: None,
            curseforge_file_id: None,
            curseforge_file_name: None,
            source_project_id: "project".to_string(),
            source_version_id: "new".to_string(),
            source: "modrinth".to_string(),
            published_at: String::new(),
        })
    }

    fn test_fresh_mod_cache(name: &str) -> (std::path::PathBuf, ModUpdateCache) {
        let root = test_root(name);
        let mods_dir = crate::instance::version_dir(&root, "缓存测试实例").join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let mut files = HashMap::new();
        let mut updates = Vec::new();
        for file_name in ["保留模组.jar", "待变模组.jar"] {
            let path = mods_dir.join(file_name);
            std::fs::write(&path, b"original").unwrap();
            let mut file = cached_mod_file(&path, file_name);
            file.modrinth_checked = true;
            file.curseforge_checked = true;
            file.curseforge_miss = super::SourceLookupMiss::NotFound;
            file.modrinth_project_id = Some("project".to_string());
            file.modrinth_version_id = Some("old".to_string());
            files.insert(mod_cache_key(file_name), file);
            updates.push(test_cached_update_plan(file_name).update);
        }
        let cache = ModUpdateCache {
            version: UPDATE_CACHE_VERSION,
            plan_generation: "cached-generation".to_string(),
            name: "缓存测试实例".to_string(),
            mc_version: "1.21.1".to_string(),
            loader: "fabric".to_string(),
            checked_at: super::now_secs().saturating_sub(60),
            files,
            updates,
            ..ModUpdateCache::default()
        };
        (root, cache)
    }

    fn write_mod_runtime(root: &std::path::Path, name: &str) {
        let dir = crate::instance::version_dir(root, name);
        let json = serde_json::json!({"id":name, "clientVersion":"1.21.1",
            "libraries":[{"name":"net.fabricmc:fabric-loader:0.16.1"}]});
        std::fs::write(dir.join(format!("{name}.json")), json.to_string()).unwrap();
    }

    #[test]
    fn 同名重建和加载器配置变化使原检测请求失效() {
        let root = test_root("mod-update-same-name-config");
        let game = root.join(".minecraft");
        let name = "版本测试";
        let instance = crate::instance::version_dir(&game, name);
        std::fs::create_dir_all(instance.join("mods")).unwrap();
        write_mod_runtime(&game, name);
        let original = test_instance_token(&game, name);
        assert!(super::lock_mod_update_runtime(&game, name, "1.21.1", "fabric").is_ok());
        assert!(super::lock_mod_update_runtime(&game, name, "1.20.1", "forge").is_err());
        std::fs::rename(&instance, game.join("original")).unwrap();
        std::fs::create_dir_all(instance.join("mods")).unwrap();
        write_mod_runtime(&game, name);
        let result = super::read_mod_update_cache_view(game.to_str().unwrap(), name, "1.21.1", "fabric", &original);
        assert!(matches!(result, Err(error) if error.contains("实例目录已变化")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 批量更新拒绝旧代际或已变化的所选制品() {
        let (fixture, cache) = test_fresh_mod_cache("mod-update-plan-generation");
        let game_root = fixture.join(".minecraft");
        std::fs::create_dir(&game_root).unwrap();
        std::fs::rename(fixture.join("versions"), game_root.join("versions")).unwrap();
        write_mod_runtime(&game_root, &cache.name);
        let game_dir = game_root.to_string_lossy();
        let file_name = "待变模组.jar";
        let plan = test_cached_update_plan(file_name);
        save_update_cache(&game_root, &cache.name, &cache).unwrap();
        super::save_cached_update_plans(
            &game_root,
            &cache.name,
            vec![plan.clone()],
            &cache.plan_generation,
        )
        .unwrap();

        for (expected, artifact, error_text) in [
            (
                "old-generation",
                plan.update.latest_file_name.as_str(),
                "更新计划已变化",
            ),
            (
                cache.plan_generation.as_str(),
                "different.jar",
                "下载文件已变化",
            ),
        ] {
            let selection = super::ModUpdateArtifactSelection {
                file_name: file_name.to_string(),
                source: plan.update.source.clone(),
                project_id: plan.update.project_id.clone(),
                latest_version_id: plan.update.latest_version_id.clone(),
                latest_file_name: artifact.to_string(),
            };
            let result = super::update_mods_from_cache_blocking(
                &game_dir,
                &cache.name,
                &cache.mc_version,
                &cache.loader,
                vec![file_name.to_string()],
                expected,
                vec![selection],
                &test_instance_token(&game_root, &cache.name),
                None,
                None,
            );
            assert!(matches!(result, Err(error) if error.contains(error_text)));
        }
        let mods_dir = crate::instance::version_dir(&game_root, &cache.name).join("mods");
        assert_eq!(
            std::fs::read(mods_dir.join(file_name)).unwrap(),
            b"original"
        );
        assert_eq!(std::fs::read_dir(mods_dir).unwrap().count(), 2);
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn 刷新更新计划需要展示缓存与计划日志均保持原代际() {
        let original = ModUpdateCache {
            plan_generation: "original".to_string(),
            ..ModUpdateCache::default()
        };
        let mut refreshed = original.clone();
        refreshed.plan_generation = "refreshed".to_string();
        for (current_cache, current_plan, valid) in [
            (&original, "original", true),
            (&refreshed, "original", false),
            (&original, "refreshed", false),
            (&refreshed, "refreshed", false),
        ] {
            let result = super::require_unchanged_mod_refresh_cache(
                Some(&original), Some(current_cache), &original.plan_generation, current_plan,
            );
            if valid {
                result.unwrap();
            } else {
                assert!(result.unwrap_err().contains("更新计划已变化"));
            }
        }
    }

    #[test]
    fn 更新快照在无缓存旧格式和运行环境变化后仍可提交未变文件() {
        for cache_state in ["missing", "old-version", "loader", "game", "current"] {
            let (root, mut cache) = test_fresh_mod_cache("mod-refresh-snapshot-migration");
            match cache_state {
                "old-version" => cache.version = UPDATE_CACHE_VERSION - 1,
                "loader" => cache.loader = "forge".to_string(),
                "game" => cache.mc_version = "1.20.1".to_string(),
                _ => {}
            }
            if cache_state != "missing" {
                save_update_cache(&root, &cache.name, &cache).unwrap();
            }
            let old_cache = super::load_update_cache(&root, &cache.name);
            let valid_cache = old_cache.as_ref().filter(|item| {
                item.version == UPDATE_CACHE_VERSION
                    && super::cache_runtime_matches(item, "1.21.1", "fabric")
            });
            let mut files = super::scan_local_mod_files(&root, &cache.name, valid_cache).unwrap();
            let initial = super::local_mod_snapshot(&mut files).unwrap();
            assert!(files.iter().all(|file| file.sha1.is_some()));

            let current_cache = super::load_update_cache(&root, &cache.name);
            let mut current =
                super::scan_local_mod_files(&root, &cache.name, current_cache.as_ref()).unwrap();
            assert_eq!(
                super::local_mod_snapshot(&mut current).unwrap(),
                initial,
                "未变文件不应因缓存状态 {} 被丢弃",
                cache_state
            );
            super::save_update_cache_view(
                &root,
                &cache.name,
                &cache.name,
                "1.21.1",
                "fabric",
                &files,
                &[],
                None,
                Some("snapshot-migration"),
                None,
                "测试刷新完成".to_string(),
                None,
                &[],
            )
            .unwrap();
            let saved = super::load_update_cache(&root, &cache.name).unwrap();
            assert_eq!(saved.version, UPDATE_CACHE_VERSION);
            assert!(super::cache_runtime_matches(&saved, "1.21.1", "fabric"));
            let mut reread = super::scan_local_mod_files(&root, &cache.name, Some(&saved)).unwrap();
            assert_eq!(super::local_mod_snapshot(&mut reread).unwrap(), initial);
            assert_eq!(
                root.canonicalize().unwrap().parent().unwrap(),
                std::env::temp_dir().canonicalize().unwrap()
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 更新快照在有无有效缓存时均识别同大小同时间戳的内容替换() {
        for cache_state in ["missing", "old-version", "loader", "current"] {
            let (root, mut cache) = test_fresh_mod_cache("mod-refresh-snapshot-replaced");
            match cache_state {
                "old-version" => cache.version = UPDATE_CACHE_VERSION - 1,
                "loader" => cache.loader = "forge".to_string(),
                _ => {}
            }
            let disk_cache = (cache_state != "missing").then_some(&cache);
            let valid_cache = disk_cache.filter(|item| {
                item.version == UPDATE_CACHE_VERSION
                    && super::cache_runtime_matches(item, "1.21.1", "fabric")
            });
            let mut files = super::scan_local_mod_files(&root, &cache.name, valid_cache).unwrap();
            let initial = super::local_mod_snapshot(&mut files).unwrap();
            let path = crate::instance::version_dir(&root, &cache.name)
                .join("mods")
                .join("待变模组.jar");
            let metadata = std::fs::metadata(&path).unwrap();
            let modified = metadata.modified().unwrap();
            std::fs::write(&path, b"replaced").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            let changed_metadata = std::fs::metadata(&path).unwrap();
            assert_eq!(changed_metadata.len(), metadata.len());
            assert_eq!(changed_metadata.modified().unwrap(), modified);
            let mut current = super::scan_local_mod_files(&root, &cache.name, disk_cache).unwrap();
            assert_ne!(
                super::local_mod_snapshot(&mut current).unwrap(),
                initial,
                "内容替换必须被检测到，缓存状态 {}",
                cache_state
            );
            assert_eq!(
                root.canonicalize().unwrap().parent().unwrap(),
                std::env::temp_dir().canonicalize().unwrap()
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn 更新扫描保留可用文件且不丢占用文件的来源() {
        use std::os::windows::fs::OpenOptionsExt;
        let (root, cache) = test_fresh_mod_cache("mod-refresh-locked-file");
        let name = "待变模组.jar";
        let path = crate::instance::version_dir(&root, &cache.name).join("mods").join(name);
        let locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap();
        let (files, skipped) = super::scan_local_mod_files_with_warnings(
            &root, &cache.name, Some(&cache), true,
        ).unwrap();
        assert_eq!(skipped, [name]);
        assert_eq!(files.len(), 1);
        let mut next = super::build_update_cache(
            &cache.name, &cache.mc_version, &cache.loader, &files, Vec::new(),
        );
        super::preserve_skipped_mod_sources(&mut next, Some(&cache), &skipped);
        assert!(next.files[name] == cache.files[name]);
        drop(locked);
        let (unlocked, skipped) = super::scan_local_mod_files_with_warnings(
            &root, &cache.name, Some(&next), true,
        ).unwrap();
        assert!(skipped.is_empty());
        assert!(super::cache_is_stale(&next, &cache.mc_version, &cache.loader, &unlocked, &skipped));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 更新快照无法读取实际文件时必须失败() {
        let (root, cache) = test_fresh_mod_cache("mod-refresh-snapshot-missing-file");
        let mut files = super::scan_local_mod_files(&root, &cache.name, None).unwrap();
        std::fs::remove_file(&files[0].path).unwrap();
        assert!(super::local_mod_snapshot(&mut files).is_err());
        assert_eq!(
            root.canonicalize().unwrap().parent().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cf识别保存真实下载地址且不覆盖_mr地址() {
        let mut files = vec![super::LocalModFile {
            file_name: "本地改名.jar".into(),
            cached_file_name: None,
            rel: "mods/本地改名.jar".into(),
            path: "本地改名.jar".into(),
            enabled: true,
            size: 1,
            modified_ms: 0,
            changed: false,
            sources: super::DetectedSources::default(),
            sha1: None,
            sha512: None,
            fingerprint: None,
            modrinth_checked: false,
            curseforge_checked: false,
            mrpack_source: None,
            mrpack_downloads: Vec::new(),
        }];
        let cf_url = "https://edge.forgecdn.net/files/123/456/original.jar".to_string();
        super::apply_online_refresh_event(
            &mut files,
            super::OnlineRefreshEvent::CurseForgeLookup {
                index: 0,
                source: Some(super::CurseForgeSource {
                    project_id: 7,
                    file_id: 123456,
                }),
                downloads: vec![cf_url.clone()],
                miss: super::SourceLookupMiss::Unconfirmed,
            },
            &mut Vec::new(),
        );
        assert_eq!(files[0].mrpack_downloads, vec![cf_url.clone()]);
        assert_eq!(files[0].mrpack_source.as_deref(), Some("curseforge"));
        let mr_url = "https://cdn.modrinth.com/original.jar".to_string();
        super::apply_online_refresh_event(
            &mut files,
            super::OnlineRefreshEvent::ModrinthLookup {
                index: 0,
                source: Some(super::ModrinthSource {
                    project_id: "mr".into(),
                    version_id: "v".into(),
                }),
                downloads: vec![mr_url.clone()],
            },
            &mut Vec::new(),
        );
        super::apply_online_refresh_event(
            &mut files,
            super::OnlineRefreshEvent::CurseForgeLookup {
                index: 0,
                source: None,
                downloads: vec![cf_url],
                miss: super::SourceLookupMiss::Ambiguous,
            },
            &mut Vec::new(),
        );
        assert_eq!(files[0].mrpack_downloads, vec![mr_url]);
    }

    #[test]
    fn mrpack缓存不再按本地文件名伪造_cf地址() {
        let (root, mut cache) = test_fresh_mod_cache("mrpack-real-cf-url");
        let package_path = crate::instance::version_dir(&root, &cache.name)
            .join("mods")
            .join("保留模组.jar");
        let selected = [("mods/保留模组.jar", package_path.as_path())];
        for file in cache.files.values_mut() {
            file.curseforge_project_id = Some(7);
            file.curseforge_file_id = Some(123456);
        }
        save_update_cache(&root, &cache.name, &cache).unwrap();
        assert!(super::load_cached_mrpack_downloads(
            &root,
            &cache.name,
            &cache.mc_version,
            &cache.loader,
            selected,
        )
        .is_empty());
        let real_url = "https://edge.forgecdn.net/files/123/456/original.jar".to_string();
        cache
            .files
            .get_mut(&mod_cache_key("保留模组.jar"))
            .unwrap()
            .mrpack_downloads = vec![real_url.clone()];
        save_update_cache(&root, &cache.name, &cache).unwrap();
        let downloads = super::load_cached_mrpack_downloads(
            &root,
            &cache.name,
            &cache.mc_version,
            &cache.loader,
            selected,
        );
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads["mods/保留模组.jar"].downloads, vec![real_url]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 启停后更新使用实际文件名并保留启用状态() {
        for originally_enabled in [true, false] {
            let (root, mut cache) = test_fresh_mod_cache("mod-update-toggle");
            let mods_dir = crate::instance::version_dir(&root, &cache.name).join("mods");
            let enabled_name = "待变模组.jar";
            let disabled_name = "待变模组.jar.disabled";
            let key = mod_cache_key(enabled_name);
            let current_name = if originally_enabled {
                disabled_name
            } else {
                std::fs::rename(mods_dir.join(enabled_name), mods_dir.join(disabled_name)).unwrap();
                let mut entry = cache.files.remove(&key).unwrap();
                entry.file_name = disabled_name.to_string();
                entry.rel = format!("mods/{}", disabled_name);
                cache.files.insert(mod_cache_key(disabled_name), entry);
                let update = cache
                    .updates
                    .iter_mut()
                    .find(|item| mod_cache_key(&item.file_name) == key)
                    .unwrap();
                update.file_name = disabled_name.to_string();
                update.enabled = false;
                std::fs::rename(mods_dir.join(disabled_name), mods_dir.join(enabled_name)).unwrap();
                enabled_name
            };
            if originally_enabled {
                std::fs::rename(mods_dir.join(enabled_name), mods_dir.join(disabled_name)).unwrap();
            }
            let files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
            assert!(!super::local_cache_changed(&cache, &files));
            let selected = HashSet::from([mod_cache_key(current_name)]);
            let updates =
                super::resolve_selected_cached_updates(&cache, &files, &selected).unwrap();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].file_name, current_name);
            assert_eq!(updates[0].enabled, !originally_enabled);
            super::migrate_toggled_cache_names(&mut cache, &files);

            let temp_dir = root.join("temp");
            std::fs::create_dir_all(&temp_dir).unwrap();
            let pending = prepare_single_mod_update(
                &mods_dir,
                &temp_dir,
                0,
                &updates[0],
                test_plan("new.jar"),
                false,
            )
            .unwrap();
            std::fs::write(&pending.temp_path, b"new-version").unwrap();
            let prepared = prepare_staged_mod_update(&cache, &pending, None).unwrap();
            assert_eq!(prepared.rollback_record.old_file_name, current_name);
            let backup = prepared.backup_path.clone();
            let staged = apply_prepared_mod_updates(
                &root,
                &cache.name,
                &mods_dir,
                vec![(&pending, prepared)],
                || Ok(()),
            )
            .unwrap();
            for item in staged {
                item.commit(&mut cache);
            }
            assert_eq!(
                pending.target_file_name,
                if originally_enabled {
                    "new.jar.disabled"
                } else {
                    "new.jar"
                }
            );
            assert_eq!(std::fs::read(&pending.target_path).unwrap(), b"new-version");
            assert_eq!(std::fs::read(backup).unwrap(), b"original");
            assert!(!mods_dir.join(current_name).exists());
            assert_eq!(
                std::fs::read(mods_dir.join("保留模组.jar")).unwrap(),
                b"original"
            );
            assert_eq!(
                root.canonicalize().unwrap().parent().unwrap(),
                std::env::temp_dir().canonicalize().unwrap()
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 更新计划拒绝缺失或变化的文件() {
        for state in ["missing", "changed"] {
            let (root, cache) = test_fresh_mod_cache("mod-update-current-file");
            let mods_dir = crate::instance::version_dir(&root, &cache.name).join("mods");
            let path = mods_dir.join("待变模组.jar");
            match state {
                "missing" => std::fs::remove_file(&path).unwrap(),
                _ => std::fs::write(&path, b"changed-content").unwrap(),
            }
            let files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
            let selected = HashSet::from([mod_cache_key("待变模组.jar")]);
            let error = super::resolve_selected_cached_updates(&cache, &files, &selected)
                .err()
                .unwrap();
            let expected = match state {
                "missing" => "已不存在",
                _ => "已发生变化",
            };
            assert!(error.contains(expected), "{}", error);
            assert_eq!(
                root.canonicalize().unwrap().parent().unwrap(),
                std::env::temp_dir().canonicalize().unwrap()
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 同名启停文件保留各自的更新身份() {
        let (root, mut cache) = test_fresh_mod_cache("mod-update-physical-identity");
        let enabled_name = "待变模组.jar";
        let disabled_name = "待变模组.jar.disabled";
        let mods_dir = crate::instance::version_dir(&root, &cache.name).join("mods");
        let disabled = mods_dir.join(disabled_name);
        std::fs::write(&disabled, b"other installed version").unwrap();
        let mut entry = cache.files[enabled_name].clone();
        entry.file_name = disabled_name.to_string();
        entry.rel = format!("mods/{disabled_name}");
        let metadata = std::fs::metadata(&disabled).unwrap();
        entry.size = metadata.len();
        entry.modified_ms = super::system_time_ms(metadata.modified().unwrap());
        entry.sha1 = Some(crate::downloader::fs::hash_file_sha1(&disabled).unwrap());
        cache.files.insert(mod_cache_key(disabled_name), entry);
        let mut disabled_update = test_update(disabled_name, "disabled-new.jar");
        disabled_update.enabled = false;
        cache.updates.push(disabled_update);

        let files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
        assert!(!super::local_cache_changed(&cache, &files));
        let selected = HashSet::from([mod_cache_key(enabled_name), mod_cache_key(disabled_name)]);
        let updates = super::resolve_selected_cached_updates(&cache, &files, &selected).unwrap();
        assert_eq!(updates.len(), 2);
        assert!(updates
            .iter()
            .any(|item| item.file_name == enabled_name && item.enabled));
        assert!(updates.iter().any(|item| item.file_name == disabled_name
            && !item.enabled
            && item.latest_file_name == "disabled-new.jar"));
        assert_eq!(
            root.canonicalize().unwrap().parent().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 中文和英文_mod_文件名安全去除大小写禁用后缀() {
        for (name, expected) in [
            ("中文模组.jar", None),
            ("example.jar", None),
            ("a.jar", None),
            (".disabled", None),
            ("example.jar.disabled", Some("example.jar")),
            ("example.jar.DISABLED", Some("example.jar")),
            ("中文模组.jar.DiSaBlEd", Some("中文模组.jar")),
        ] {
            assert_eq!(
                super::strip_disabled_suffix_case_insensitive(name),
                expected
            );
        }
        assert_eq!(mod_cache_key("中文模组.jar"), "中文模组.jar");
        assert_eq!(
            mod_cache_key("中文模组.jar.DISABLED"),
            "中文模组.jar.DISABLED"
        );
    }

    #[test]
    fn 新鲜缓存新增或同名替换后立即查询完整更新列表() {
        for replace_existing in [false, true] {
            let (root, cache) = test_fresh_mod_cache("mod-refresh-changed");
            let mods_dir = crate::instance::version_dir(&root, &cache.name).join("mods");
            let changed_name = if replace_existing {
                let path = mods_dir.join("待变模组.jar");
                let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
                std::fs::write(&path, b"replaced").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
                "待变模组.jar"
            } else {
                std::fs::write(mods_dir.join("新增模组.jar"), b"added").unwrap();
                "新增模组.jar"
            };
            let mut files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
            assert!(files
                .iter()
                .any(|file| file.file_name == changed_name && file.changed));
            let refreshed = super::refresh_mod_update_data_with(
                Some(&cache),
                &mut files,
                false,
                |files, options| {
                    assert!(options.should_check_updates);
                    assert!(options.should_refresh_sources);
                    assert!(options.changed_only);
                    assert!(!options.force_missing_recheck);
                    assert_eq!(options.checked_at_override, None);
                    assert!(files
                        .iter()
                        .any(|file| file.file_name == "保留模组.jar" && !file.changed));
                    Ok(files
                        .iter()
                        .map(|file| test_cached_update_plan(&file.file_name))
                        .collect())
                },
            )
            .unwrap();
            assert_eq!(refreshed.updates.len(), files.len());
            assert!(refreshed
                .updates
                .iter()
                .any(|update| update.file_name == changed_name));
            assert!(refreshed
                .updates
                .iter()
                .any(|update| update.file_name == "保留模组.jar"));
            assert_eq!(refreshed.update_plans.len(), refreshed.updates.len());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 新鲜未变缓存及启用禁用切换继承更新且不访问网络() {
        let (root, cache) = test_fresh_mod_cache("mod-refresh-unchanged");
        let mods_dir = crate::instance::version_dir(&root, &cache.name).join("mods");
        for disabled in [false, true, false] {
            let current_name = if disabled {
                "保留模组.jar.DISABLED"
            } else {
                "保留模组.jar"
            };
            let other_name = if disabled {
                "保留模组.jar"
            } else {
                "保留模组.jar.DISABLED"
            };
            if mods_dir.join(other_name).exists() {
                std::fs::rename(mods_dir.join(other_name), mods_dir.join(current_name)).unwrap();
            }
            let mut files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
            let refreshed =
                super::refresh_mod_update_data_with(Some(&cache), &mut files, false, |_, _| {
                    panic!("新鲜未变缓存不应访问在线查询")
                })
                .unwrap();
            assert!(!refreshed.options.should_check_updates);
            assert_eq!(
                refreshed.options.checked_at_override,
                Some(cache.checked_at)
            );
            assert_eq!(refreshed.updates.len(), cache.updates.len());
            let update = refreshed
                .updates
                .iter()
                .find(|update| update.file_name == current_name)
                .unwrap();
            assert_eq!(update.enabled, !disabled);
            assert!(refreshed.update_plans.is_empty());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 未完成来源检查时不限定变化文件且查询失败不提交新结果() {
        let (root, mut cache) = test_fresh_mod_cache("mod-refresh-pending");
        cache
            .files
            .get_mut("保留模组.jar")
            .unwrap()
            .curseforge_checked = false;
        let before = serde_json::to_value(&cache).unwrap();
        let mut files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
        let result =
            super::refresh_mod_update_data_with(Some(&cache), &mut files, false, |_, options| {
                assert!(options.should_refresh_sources);
                assert!(options.should_check_updates);
                assert!(!options.changed_only);
                assert_eq!(options.checked_at_override, None);
                Err("模拟网络失败".to_string())
            });
        assert!(result.is_err());
        assert_eq!(serde_json::to_value(&cache).unwrap(), before);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_neoforge_更新请求与平台响应采用相同兼容范围() {
        let response = serde_json::json!({"old-sha1":{
            "id":"legacy", "project_id":"project", "loaders":["forge"], "game_versions":["1.20.1"],
            "files":[{"filename":"legacy.jar", "url":"https://cdn.modrinth.com/data/fixtures/legacy.jar"}]
        }});
        for (mc, allowed, expected) in [
            ("1.20.1", true, serde_json::json!(["neoforge", "forge"])),
            ("1.20.2", false, serde_json::json!(["neoforge"])),
        ] {
            assert_eq!(
                super::modrinth_update_request_body(&[], mc, "neoforge")["loaders"],
                expected
            );
            assert_eq!(
                super::parse_modrinth_update_downloads(Some(response.clone()), "neoforge", mc)
                    .is_ok(),
                allowed
            );
            let index = serde_json::json!({"modLoader":1, "gameVersion":mc, "fileId":42});
            assert_eq!(
                super::curseforge_index_matches(&index, mc, "neoforge"),
                allowed
            );
        }
        assert!(super::parse_modrinth_update_downloads(
            Some(serde_json::json!({"sha1": {
                "id":"modern", "project_id":"project", "loaders":["neoforge"], "game_versions":["1.20.1"],
                "files":[{"filename":"modern.jar", "url":"https://example.invalid/modern.jar"}]
            }})),
            "forge",
            "1.20.1"
        )
        .is_err());
    }

    #[test]
    fn quilt_批量更新请求和返回校验同时支持_fabric() {
        let body =
            super::modrinth_update_request_body(&["old-sha1".to_string()], "1.20.1", "quilt");
        assert_eq!(body["loaders"], serde_json::json!(["quilt", "fabric"]));
        assert_eq!(body["game_versions"], serde_json::json!(["1.20.1"]));
        assert_eq!(body["hashes"], serde_json::json!(["old-sha1"]));
        assert_eq!(
            super::modrinth_update_request_body(&[], "1.20.1", "forge")["loaders"],
            serde_json::json!(["forge"])
        );
        for (loader, tag, allowed) in [
            ("quilt", "fabric", true),
            ("quilt", "quilt", true),
            ("quilt", "forge", false),
            ("fabric", "quilt", false),
            ("forge", "fabric", false),
        ] {
            let response = serde_json::json!({"old-sha1":{
                "id":"N5XeV21r","project_id":"project","loaders":[tag],"game_versions":["1.20.1"],
                "files":[{"filename":"appleskin.jar","url":"https://cdn.modrinth.com/data/fixtures/appleskin.jar"}]
            }});
            let result = super::parse_modrinth_update_downloads(Some(response), loader, "1.20.1");
            assert_eq!(result.is_ok(), allowed, "{loader}/{tag}");
            if allowed {
                assert_eq!(result.unwrap().0["old-sha1"].info.version_id, "N5XeV21r");
            }
        }
    }

    #[test]
    fn mr_批量更新剔除单条坏结果并保留有效项() {
        let result = super::parse_modrinth_update_downloads(
            Some(serde_json::json!({
                "good":{"id":"valid","project_id":"project","loaders":["fabric"],"game_versions":["1.20.1"],
                    "files":[{"filename":"valid.jar","url":"https://cdn.modrinth.com/data/fixtures/valid.jar"}]},
                "wrong-game":{"id":"wrong","project_id":"project","loaders":["fabric"],"game_versions":["1.21"],
                    "files":[{"filename":"wrong.jar","url":"https://example.invalid/wrong.jar"}]},
                "missing-url":{"id":"missing","project_id":"project","loaders":["fabric"],"game_versions":["1.20.1"],
                    "files":[{"filename":"missing.jar"}]}
            })),
            "fabric", "1.20.1",
        ).unwrap();
        assert_eq!(result.0.len(), 1);
        assert_eq!(result.0["good"].project_id.as_deref(), Some("project"));
        assert_eq!(result.1.len(), 1);
    }

    #[test]
    fn quilt_cf_更新索引接受两种平台但不跨游戏版本() {
        for (loader, tag, allowed) in [
            ("quilt", 4, true),
            ("quilt", 5, true),
            ("quilt", 1, false),
            ("quilt", 6, false),
            ("fabric", 5, false),
            ("forge", 4, false),
            ("forge", 1, true),
        ] {
            let index = serde_json::json!({"modLoader":tag,"gameVersion":"1.20.1","fileId":42});
            assert_eq!(
                super::curseforge_index_matches(&index, "1.20.1", loader),
                allowed
            );
            assert!(!super::curseforge_index_matches(&index, "1.21.1", loader));
        }
    }

    #[test]
    fn 批量更新使用实际文件核验_curseforge_项目与_运行环境() {
        let old = super::SourceLookupFile {
            index: 0,
            file_name: "old.jar".to_string(),
            enabled: true,
            sha1: Some("old-hash".to_string()),
            fingerprint: None,
            modrinth: None,
            curseforge: Some(super::CurseForgeSource {
                project_id: 7,
                file_id: 8,
            }),
            modrinth_checked: true,
            curseforge_checked: true,
            changed: false,
        };
        for (project, versions, name, expected) in [
            (7, ["1.20.1", "Fabric"], "new.JAR", true),
            (9, ["1.20.1", "Fabric"], "new.jar", false),
            (0, ["1.20.1", "Fabric"], "new.jar", false),
            (7, ["1.20.2", "Fabric"], "new.jar", false),
            (7, ["1.20.1", "Forge"], "new.jar", false),
            (7, ["1.20.1", "Fabric"], "new.zip", false),
        ] {
            let response = serde_json::json!({
                "id": 42, "modId": project, "gameVersions": versions, "fileName": name,
            });
            let files = super::curseforge_file_to_download_info(&response, "1.20.1", "quilt")
                .map(|file| HashMap::from([(42, file)]))
                .unwrap_or_default();
            let (plans, mismatch) =
                super::build_curseforge_update_plans(HashMap::from([(42, vec![&old])]), &files, &mut HashSet::new());
            assert_eq!(plans.len() == 1, expected, "{response}");
            assert_eq!(mismatch, usize::from(project == 9));
        }
    }

    #[test]
    fn 非_jar_文件不能成为批量更新目标() {
        let response = serde_json::json!({"old-sha1":{
            "id":"new", "project_id":"project", "loaders":["fabric"], "game_versions":["1.20.1"],
            "files":[{"filename":"new.zip", "url":"https://example.invalid/new.zip"}]
        }});
        assert!(
            super::parse_modrinth_update_downloads(Some(response), "fabric", "1.20.1").is_err()
        );
        let mut cached = test_cached_update_plan("old.jar");
        cached.update.latest_file_name = "new.zip".to_string();
        let plan = super::cached_plan_to_download_plan(&cached).unwrap();
        assert!(prepare_single_mod_update(
            std::path::Path::new("mods"),
            std::path::Path::new("temporary"),
            0,
            &cached.update,
            plan,
            false,
        )
        .is_err());
    }

    #[test]
    fn 更新查询区分有效空结果与接口失败() {
        assert!(super::parse_modrinth_update_downloads(None, "fabric", "1.20.1").is_err());
        assert!(super::parse_modrinth_update_downloads(
            Some(serde_json::json!([])),
            "fabric",
            "1.20.1"
        )
        .is_err());
        assert!(super::parse_modrinth_update_downloads(
            Some(serde_json::json!({"error":"offline"})),
            "fabric",
            "1.20.1"
        )
        .is_err());
        assert!(super::parse_modrinth_update_downloads(
            Some(serde_json::json!({})),
            "fabric",
            "1.20.1"
        )
        .unwrap()
        .0
        .is_empty());
        assert!(super::parse_curseforge_update_items(None).is_err());
        assert!(super::parse_curseforge_update_items(Some(serde_json::json!("offline"))).is_err());
        assert!(super::parse_curseforge_update_items(Some(serde_json::json!([]))).is_err());
        assert!(
            super::parse_curseforge_update_items(Some(serde_json::json!({"error":"offline"})))
                .is_err()
        );
        assert!(
            super::parse_curseforge_update_items(Some(serde_json::json!({"data":[]})))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn 单一来源失败仍可提交已确认计划() {
        let (root, cache) = test_fresh_mod_cache("mod-refresh-single-source");
        let files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
        let plan = super::UpdateLookupPlan {
            update: test_update("保留模组.jar", "new.jar"),
            downloads: vec!["https://example.invalid/new.jar".to_string()],
            sha1: None,
            curseforge_file_id: None,
            curseforge_file_name: None,
            source_project_id: "project".to_string(),
            source_version_id: "new".to_string(),
            source: "modrinth".to_string(),
            published_at: String::new(),
        };
        let (plans, warnings) = super::finish_online_refresh(
            Ok(super::ProviderUpdateRefresh::default()),
            Err("CF 离线".to_string()),
            vec![plan],
            &files,
            &[],
        )
        .unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(warnings, vec!["CF 离线"]);
        assert!(super::finish_online_refresh(
            Err("MR 离线".to_string()),
            Ok(super::ProviderUpdateRefresh::default()),
            Vec::new(),
            &[],
            &[],
        )
        .is_err());
        assert!(super::finish_online_refresh(
            Ok(super::ProviderUpdateRefresh::default()),
            Ok(super::ProviderUpdateRefresh::default()),
            Vec::new(),
            &[],
            &[],
        )
        .unwrap()
        .0
        .is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 部分更新失败保留仍匹配的旧计划并迁移启停名称() {
        let (root, mut cache) = test_fresh_mod_cache("mod-refresh-partial-retention");
        let mods = crate::instance::version_dir(&root, &cache.name).join("mods");
        let other = mods.join("另一平台.jar");
        std::fs::write(&other, b"curseforge mod").unwrap();
        let mut other_file = cached_mod_file(&other, "另一平台.jar");
        super::set_cached_mod_source(&mut other_file, "curseforge", "7", "41", &[]);
        cache.files.insert(other_file.file_name.clone(), other_file);
        std::fs::rename(
            mods.join("保留模组.jar"),
            mods.join("保留模组.jar.disabled"),
        )
        .unwrap();
        std::fs::write(mods.join("待变模组.jar"), b"has changed").unwrap();
        let files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
        let mut wrong_project = test_cached_update_plan("保留模组.jar");
        wrong_project.source_project_id = "other-project".to_string();
        let previous = [
            test_cached_update_plan("待变模组.jar"),
            wrong_project,
            test_cached_update_plan("保留模组.jar"),
        ];
        let fresh = super::UpdateLookupPlan {
            update: test_update("另一平台.jar", "new.jar"),
            downloads: vec!["https://example.invalid/new.jar".to_string()],
            sha1: None,
            curseforge_file_id: Some(42),
            curseforge_file_name: Some("new.jar".to_string()),
            source_project_id: "7".to_string(),
            source_version_id: "42".to_string(),
            source: "curseforge".to_string(),
            published_at: String::new(),
        };
        let (plans, warnings) = super::finish_online_refresh(
            Err("MR 离线".to_string()),
            Ok(super::ProviderUpdateRefresh::default()),
            vec![fresh],
            &files,
            &previous,
        )
        .unwrap();
        assert_eq!(warnings, vec!["MR 离线"]);
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[1].key, "保留模组.jar.disabled");
        assert!(!plans[1].update.enabled);
        assert_eq!(plans[1].source_project_id, "project");
        assert_eq!(plans[1].checked_at_ms, previous[2].checked_at_ms);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 更新来源待确认时禁止推断且只继续保留未查询的旧计划() {
        let (root, cache) = test_fresh_mod_cache("mod-update-confirmed-misses");
        let mut files = super::scan_local_mod_files(&root, &cache.name, Some(&cache)).unwrap();
        let file = files.iter_mut().find(|file| file.file_name == "待变模组.jar").unwrap();
        for miss in [super::SourceLookupMiss::Unconfirmed, super::SourceLookupMiss::Ambiguous] {
            file.sources.curseforge_miss = miss;
            assert!(file.sources.resolved_project().is_none());
        }
        file.sources.curseforge_miss = super::SourceLookupMiss::NotFound;
        assert!(file.sources.permits_update("modrinth", "project"));
        let (plans, _) = super::finish_online_refresh(
            Ok(super::ProviderUpdateRefresh {
                incomplete_updates: true,
                confirmed_updates: HashSet::from(["保留模组.jar".to_string()]),
                warnings: vec!["部分查询失败".into()],
                ..Default::default()
            }),
            Ok(Default::default()),
            Vec::new(),
            &files,
            &[test_cached_update_plan("待变模组.jar"), test_cached_update_plan("保留模组.jar")],
        ).unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].key, "待变模组.jar");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 未知来源识别失败后仍查询已知_modrinth_更新() {
        let known = super::SourceLookupFile {
            index: 0,
            file_name: "known.jar".to_string(),
            enabled: true,
            sha1: Some("known-hash".to_string()),
            fingerprint: None,
            modrinth: Some(super::ModrinthSource {
                project_id: "known-project".to_string(),
                version_id: "old".to_string(),
            }),
            curseforge: None,
            modrinth_checked: true,
            curseforge_checked: false,
            changed: false,
        };
        let unknown = super::SourceLookupFile {
            index: 1,
            file_name: "unknown.jar".to_string(),
            sha1: Some("unknown-hash".to_string()),
            modrinth: None,
            modrinth_checked: false,
            changed: true,
            ..known.clone()
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut checked_known = false;
        let warnings = super::refresh_modrinth_worker(
            vec![known, unknown],
            false,
            false,
            true,
            true,
            tx,
            |hashes| {
                assert_eq!(hashes, &["unknown-hash"]);
                None
            },
            |files| {
                assert_eq!(
                    files[0].modrinth.as_ref().unwrap().project_id,
                    "known-project"
                );
                assert!(files[1].modrinth.is_none());
                checked_known = true;
                Ok(super::ProviderUpdateLookup::default())
            },
        )
        .unwrap();
        assert!(checked_known);
        assert_eq!(warnings.warnings, vec!["Modrinth 来源查询失败"]);
        assert!(!warnings.incomplete_updates);
    }

    #[test]
    fn mr_镜像漏项和哈希不匹配由官方补齐() {
        let hashes = ["a".repeat(40), "b".repeat(40), "c".repeat(40), "d".repeat(40)];
        let record = |hash: &str| serde_json::json!({
            "id": "version", "project_id": "project", "files": [{"hashes": {"sha1": hash}}]
        });
        let mut result = super::ModrinthBatch {
            matches: std::collections::HashMap::new(),
            checked: std::collections::HashSet::new(),
        };
        let mut mirror = serde_json::Map::new();
        mirror.insert(hashes[0].clone(), record(&hashes[0]));
        mirror.insert(hashes[1].clone(), record(&hashes[0]));
        super::merge_modrinth_batch(&mut result, &hashes, &mirror, false, &super::parse_modrinth_source);
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.checked.len(), 1);
        let mut official = serde_json::Map::new();
        official.insert(hashes[1].to_ascii_uppercase(), record(&hashes[1]));
        official.insert(hashes[2].clone(), record(&hashes[0]));
        super::merge_modrinth_batch(&mut result, &hashes[1..], &official, true, &super::parse_modrinth_source);
        assert_eq!(result.matches.len(), 2);
        assert!(result.checked.contains(&hashes[1]));
        assert!(!result.checked.contains(&hashes[2]));
        assert!(result.checked.contains(&hashes[3]));
    }

    #[test]
    fn cf_批量漏项由后续来源补齐后才能成功() {
        let mut found = std::collections::HashMap::new();
        let first = serde_json::json!([{ "id": 101, "name": "第一个项目" }, { "id": 202 }]);
        assert!(super::collect_required_curseforge_items(
            &[101, 202],
            first.as_array().unwrap(),
            &mut found,
            &|_, item| item["name"].is_string(),
        )
        .is_none());
        let second = serde_json::json!([{ "id": 202, "name": "第二个项目" }]);
        let complete = super::collect_required_curseforge_items(
            &[101, 202],
            second.as_array().unwrap(),
            &mut found,
            &|_, _| true,
        )
        .unwrap();
        let items = super::parse_curseforge_update_items(Some(complete)).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], 101);
        assert_eq!(items[1]["id"], 202);
    }

    #[test]
    fn cf_批量重复或无关_id_不能掩盖漏项() {
        let mut found = std::collections::HashMap::new();
        let response = serde_json::json!([
            { "id": 101 }, { "id": 101 }, { "id": 999 }, { "name": "缺少 ID" }
        ]);
        let incomplete = super::collect_required_curseforge_items(
            &[101, 202],
            response.as_array().unwrap(),
            &mut found,
            &|_, _| true,
        );
        assert!(incomplete.is_none());
        assert_eq!(found.len(), 1);
        let warning = super::curseforge_missing_ids("项目", &[101, 202], &found).unwrap();
        assert!(warning.contains("202"));
        assert!(!warning.contains("101"));
    }

    fn test_plan(new_file_name: &str) -> UpdateDownloadPlan {
        UpdateDownloadPlan {
            file_name: new_file_name.to_string(),
            urls: vec!["https://example.invalid/new.jar".to_string()],
            cache_urls: Vec::new(),
            sha1: None,
            source_project_id: "project".to_string(),
            source_version_id: "new".to_string(),
            source: "modrinth".to_string(),
        }
    }

    fn cached_mod_file(path: &std::path::Path, file_name: &str) -> CachedModFile {
        let metadata = std::fs::metadata(path).unwrap();
        CachedModFile {
            file_name: file_name.to_string(),
            rel: format!("mods/{}", file_name),
            size: metadata.len(),
            modified_ms: metadata
                .modified()
                .ok()
                .map(system_time_ms)
                .unwrap_or_default(),
            sha1: Some(crate::downloader::fs::hash_file_sha1(path).unwrap()),
            ..CachedModFile::default()
        }
    }

    fn test_pending_update(
        mods_dir: &std::path::Path,
        temp_dir: &std::path::Path,
        index: usize,
        old_file_name: &str,
        new_file_name: &str,
    ) -> super::PendingModUpdate {
        prepare_single_mod_update(
            mods_dir,
            temp_dir,
            index,
            &test_update(old_file_name, new_file_name),
            test_plan(new_file_name),
            false,
        )
        .unwrap()
    }

    #[test]
    fn 批量更新先验证依赖且失败不创建事务或替换文件() {
        use std::io::Write;
        let write_mod = |path: &std::path::Path, metadata: serde_json::Value| {
            let mut archive = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
            archive
                .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(metadata.to_string().as_bytes()).unwrap();
            archive.finish().unwrap();
        };
        for with_provider in [false, true] {
            let root = test_root("mod-update-dependency-commit");
            let safe_name = "更新依赖实例";
            let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
            let temp_dir = root.join("temp");
            std::fs::create_dir_all(&mods_dir).unwrap();
            std::fs::create_dir_all(&temp_dir).unwrap();
            let old_path = mods_dir.join("old.jar");
            write_mod(
                &old_path,
                serde_json::json!({"id":"consumer", "version":"1.0"}),
            );
            let old_bytes = std::fs::read(&old_path).unwrap();
            if with_provider {
                write_mod(
                    &mods_dir.join("api.jar"),
                    serde_json::json!({"id":"required_api", "version":"2.0"}),
                );
            }
            let pending = test_pending_update(&mods_dir, &temp_dir, 0, "old.jar", "new.jar");
            write_mod(
                &pending.temp_path,
                serde_json::json!({
                    "schemaVersion":1, "id":"consumer", "version":"2.0", "depends":{"required_api":">=2.0"}
                }),
            );
            let new_bytes = std::fs::read(&pending.temp_path).unwrap();
            let cache = ModUpdateCache {
                files: HashMap::from([(
                    mod_cache_key("old.jar"),
                    cached_mod_file(&old_path, "old.jar"),
                )]),
                ..ModUpdateCache::default()
            };
            let prepared = prepare_staged_mod_update(&cache, &pending, None).unwrap();
            let backup = prepared.backup_path.clone();
            let result = super::apply_validated_mod_updates(
                &root,
                safe_name,
                &mods_dir,
                "fabric",
                "1.21.1",
                vec![(&pending, prepared)],
                &Default::default(),
                || Ok(()),
            );
            if with_provider {
                let staged = result.unwrap();
                assert_eq!(staged.len(), 1);
                assert!(!old_path.exists());
                assert_eq!(std::fs::read(&pending.target_path).unwrap(), new_bytes);
                assert_eq!(std::fs::read(&backup).unwrap(), old_bytes);
                let store = load_mod_update_rollback_store(&root, safe_name).unwrap();
                assert!(store.active_transaction.is_none());
                assert_eq!(store.records.len(), 1);
            } else {
                assert!(result.err().unwrap().join(";").contains("required_api"));
                assert_eq!(std::fs::read(&old_path).unwrap(), old_bytes);
                assert_eq!(std::fs::read(&pending.temp_path).unwrap(), new_bytes);
                assert!(!pending.target_path.exists());
                assert!(!backup.exists());
                assert!(!mod_update_rollback_path(&root, safe_name).exists());
            }
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 更新目标存在其他文件时拒绝覆盖() {
        let root = test_root("mod-update-collision");
        let mods_dir = root.join("mods");
        let temp_dir = root.join("temp");
        std::fs::create_dir_all(&mods_dir).unwrap();
        std::fs::create_dir_all(&temp_dir).unwrap();
        std::fs::write(mods_dir.join("old.jar"), b"old").unwrap();
        std::fs::write(mods_dir.join("new.jar"), b"other-mod").unwrap();

        let result = prepare_single_mod_update(
            &mods_dir,
            &temp_dir,
            0,
            &test_update("old.jar", "new.jar"),
            test_plan("new.jar"),
            false,
        );

        assert!(result.err().unwrap().contains("拒绝覆盖其他 Mod"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 更新下载请求同时携带大小和_sha1() {
        let root = test_root("mod-update-expected-file");
        let mods_dir = root.join("mods");
        let temp_dir = root.join("temp");
        std::fs::create_dir_all(&mods_dir).unwrap();
        std::fs::create_dir_all(&temp_dir).unwrap();
        std::fs::write(mods_dir.join("old.jar"), b"old").unwrap();
        let mut update = test_update("old.jar", "new.jar");
        update.file_size = 1234;
        let mut pending = prepare_single_mod_update(
            &mods_dir,
            &temp_dir,
            0,
            &update,
            UpdateDownloadPlan {
                file_name: "new.jar".to_string(),
                urls: vec!["https://example.invalid/new.jar".to_string()],
                cache_urls: Vec::new(),
                sha1: Some("0123456789012345678901234567890123456789".to_string()),
                source_project_id: "project".to_string(),
                source_version_id: "new".to_string(),
                source: "modrinth".to_string(),
            },
            false,
        )
        .unwrap();
        let request = build_mod_update_download_request(&pending);
        assert!(request.allow_resume);
        assert_eq!(request.expected_size, Some(1234));
        assert_eq!(
            request.expected_sha1.as_deref(),
            Some("0123456789012345678901234567890123456789")
        );
        pending.update.file_size = 0;
        let unknown_size = build_mod_update_download_request(&pending);
        assert_eq!(unknown_size.expected_size, None);
        assert!(unknown_size
            .check_size_limit(crate::modpack::MAX_MODPACK_ENTRY_SIZE)
            .is_ok());
        assert!(unknown_size
            .check_size_limit(crate::modpack::MAX_MODPACK_ENTRY_SIZE + 1)
            .is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn manual_rollback_fixture(
        label: &str,
        same_name: bool,
        occupied: bool,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        ModUpdateRollbackRecord,
        super::ModUpdateRollbackStore,
        super::PreparedModRollback,
    ) {
        let root = test_root(label);
        let game_root = root.join(".minecraft");
        let mods = crate::instance::version_dir(&game_root, "回档日志实例").join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        let new_name = if same_name { "old.jar" } else { "new.jar" };
        std::fs::write(mods.join("old.jar.oaoi-old"), b"old").unwrap();
        std::fs::write(mods.join(new_name), b"new").unwrap();
        if occupied {
            std::fs::write(mods.join("old.jar"), b"other").unwrap();
        }
        let record = ModUpdateRollbackRecord {
            id: "manual-rollback".to_string(),
            display_name: "回档测试".to_string(),
            old_file_name: "old.jar".to_string(),
            old_backup_file_name: "old.jar.oaoi-old".to_string(),
            old_sha1: None,
            old_source: None,
            new_file_name: new_name.to_string(),
            new_sha1: crate::downloader::fs::hash_file_sha1(&mods.join(new_name)).unwrap(),
            updated_at_ms: 1,
        };
        let mut store = super::empty_mod_update_rollback_store();
        store.instance_identity = super::instance_directory_identity(mods.parent().unwrap()).unwrap();
        store.records.push(record.clone());
        super::save_mod_update_rollback_store_unlocked(&game_root, "回档日志实例", &store).unwrap();
        let prepared = if occupied {
            assert!(super::prepare_mod_rollback(&mods, &record)
                .err()
                .unwrap()
                .contains("已被其他文件占用"));
            let displaced = mods.join("old.jar");
            let restore = mods.join("old.jar");
            let new = mods.join(new_name);
            super::PreparedModRollback {
                restore_path: restore.clone(),
                moves: vec![
                    super::prepare_manual_rollback_move(
                        &displaced,
                        &mods.join("old.jar.2.oaoi-old"),
                    )
                    .unwrap(),
                    super::prepare_manual_rollback_move(&new, &mods.join("new.jar.oaoi-old"))
                        .unwrap(),
                    super::prepare_manual_rollback_move(&mods.join("old.jar.oaoi-old"), &restore)
                        .unwrap(),
                ],
            }
        } else {
            super::prepare_mod_rollback(&mods, &record).unwrap()
        };
        (root, game_root, mods, record, store, prepared)
    }

    #[test]
    fn 手动回档各改名边界中断后均恢复原状态() {
        for (same_name, occupied) in [(false, false), (true, false), (false, true)] {
            let count = if occupied { 3 } else { 2 };
            for executed in 0..=count {
                for pending in [false, true] {
                    if executed == count && pending {
                        continue;
                    }
                    let (root, game_root, mods, record, mut store, prepared) =
                        manual_rollback_fixture("manual-rollback-interrupted", same_name, occupied);
                    let logged = executed + usize::from(pending);
                    let mut moves = prepared.moves[..logged].to_vec();
                    if !pending {
                        for entry in &mut moves {
                            entry.file_identity = None;
                        }
                    }
                    store.active_manual_rollback = Some(super::ManualModRollbackTransaction {
                        moves,
                    });
                    super::save_mod_update_rollback_store_unlocked(
                        &game_root,
                        "回档日志实例",
                        &store,
                    )
                    .unwrap();
                    for entry in prepared.moves.iter().take(executed) {
                        let (from, to, file) =
                            super::validate_manual_rollback_move(&mods, entry).unwrap();
                        super::move_opened_mod_to_vacant_path(&from, &file, &to).unwrap();
                    }
                    assert!(recover_uncommitted_mod_update_transaction(
                        &game_root,
                        "回档日志实例",
                        &mods,
                    )
                    .unwrap());
                    assert_eq!(
                        std::fs::read(mods.join(&record.new_file_name)).unwrap(),
                        b"new"
                    );
                    assert_eq!(
                        std::fs::read(mods.join("old.jar.oaoi-old")).unwrap(),
                        b"old"
                    );
                    if occupied {
                        assert_eq!(std::fs::read(mods.join("old.jar")).unwrap(), b"other");
                    } else if !same_name {
                        assert!(!mods.join("old.jar").exists());
                    }
                    let saved =
                        super::load_mod_update_rollback_store(&game_root, "回档日志实例").unwrap();
                    assert!(saved.active_manual_rollback.is_none());
                    assert_eq!(saved.records.len(), 1);
                    assert!(!recover_uncommitted_mod_update_transaction(
                        &game_root,
                        "回档日志实例",
                        &mods,
                    )
                    .unwrap());
                    std::fs::remove_dir_all(root).unwrap();
                }
            }
        }
    }

    #[test]
    fn 手动回档恢复再次中断仍能幂等完成() {
        let (root, game_root, mods, record, mut store, prepared) =
            manual_rollback_fixture("manual-rollback-recovery-restart", true, false);
        for entry in &prepared.moves {
            super::apply_manual_rollback_move(&game_root, "回档日志实例", &mods, &mut store, entry)
                .unwrap();
        }
        let last = prepared.moves.last().unwrap();
        let (from, to) = super::manual_rollback_move_paths(&mods, last).unwrap();
        std::fs::rename(to, from).unwrap();
        assert!(
            recover_uncommitted_mod_update_transaction(&game_root, "回档日志实例", &mods,).unwrap()
        );
        assert_eq!(
            std::fs::read(mods.join(&record.new_file_name)).unwrap(),
            b"new"
        );
        assert_eq!(
            std::fs::read(mods.join("old.jar.oaoi-old")).unwrap(),
            b"old"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 手动回档恢复拒绝覆盖后来修改的文件并保留日志() {
        let (root, game_root, mods, record, mut store, prepared) =
            manual_rollback_fixture("manual-rollback-conflict", false, false);
        let entry = &prepared.moves[0];
        super::apply_manual_rollback_move(&game_root, "回档日志实例", &mods, &mut store, entry)
            .unwrap();
        std::fs::write(mods.join(&record.new_file_name), b"user-edited").unwrap();
        assert!(
            recover_uncommitted_mod_update_transaction(&game_root, "回档日志实例", &mods,).is_err()
        );
        assert_eq!(
            std::fs::read(mods.join(&record.new_file_name)).unwrap(),
            b"user-edited"
        );
        assert_eq!(
            std::fs::read(mods.join(&entry.to_file_name)).unwrap(),
            b"new"
        );
        let saved = super::load_mod_update_rollback_store(&game_root, "回档日志实例").unwrap();
        assert!(saved.active_manual_rollback.is_some());
        assert_eq!(saved.records.len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_手动回档提交拒绝内容相同但身份已替换的文件() {
        let (root, game_root, mods, _, mut store, prepared) =
            manual_rollback_fixture("manual-rollback-file-identity", false, false);
        for entry in &prepared.moves {
            super::apply_manual_rollback_move(&game_root, "回档日志实例", &mods, &mut store, entry)
                .unwrap();
        }
        let journal = store.active_manual_rollback.as_ref().unwrap();
        let pinned = super::validate_manual_rollback_dependencies(
            &game_root, "回档日志实例", &mods, journal, &Default::default(),
        ).unwrap();
        let retained = mods.join("retained-original.jar");
        assert!(std::fs::rename(&prepared.restore_path, &retained).is_err());
        drop(pinned);
        std::fs::rename(&prepared.restore_path, &retained).unwrap();
        std::fs::write(&prepared.restore_path, b"old").unwrap();
        let error = super::validate_manual_rollback_dependencies(
            &game_root, "回档日志实例", &mods, journal, &Default::default(),
        ).unwrap_err();
        assert!(error.contains("回档结果已发生变化"), "{error}");
        assert_eq!(std::fs::read(&retained).unwrap(), b"old");
        assert_eq!(std::fs::read(&prepared.restore_path).unwrap(), b"old");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 新记录按旧版摘要检查备份且兼容旧回档记录() {
        let (root, _, mods, mut record, _, _) =
            manual_rollback_fixture("manual-rollback-old-digest", false, false);
        let backup = mods.join(&record.old_backup_file_name);
        let saved_json = serde_json::to_value(&record).unwrap();
        assert!(saved_json.get("oldSha1").is_none());
        let legacy: ModUpdateRollbackRecord = serde_json::from_value(saved_json).unwrap();
        assert!(super::prepare_mod_rollback(&mods, &legacy).is_ok());

        record.old_sha1 = Some(crate::downloader::fs::hash_file_sha1(&backup).unwrap());
        assert!(super::prepare_mod_rollback(&mods, &record).is_ok());
        std::fs::write(&backup, b"changed backup").unwrap();
        let result = super::prepare_mod_rollback(&mods, &record);
        assert!(matches!(result, Err(error) if error.contains("旧版备份已被修改")));
        assert_eq!(
            std::fs::read(mods.join(&record.new_file_name)).unwrap(),
            b"new"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 手动回档提交后清除日志且保留新版备份() {
        let (root, game_root, mods, record, _, _) =
            manual_rollback_fixture("manual-rollback-commit", true, false);
        let result = super::rollback_mod_updates_blocking(
            root.to_str().unwrap(),
            "回档日志实例",
            &test_instance_token(&game_root, "回档日志实例"),
            vec![record.id],
            None,
        )
        .unwrap();
        assert_eq!(result.succeeded.len(), 1);
        assert!(result.failed.is_empty());
        assert_eq!(std::fs::read(mods.join("old.jar")).unwrap(), b"old");
        assert_eq!(
            std::fs::read(mods.join("old.jar.1.oaoi-old")).unwrap(),
            b"new"
        );
        let store = super::load_mod_update_rollback_store(&game_root, "回档日志实例").unwrap();
        assert!(store.active_manual_rollback.is_none());
        assert!(store.records.is_empty());
        assert!(
            !recover_uncommitted_mod_update_transaction(&game_root, "回档日志实例", &mods,)
                .unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 手动回档恢复进度保存失败后重试仍安全() {
        use std::os::windows::fs::OpenOptionsExt;
        let (root, game_root, mods, record, mut store, prepared) =
            manual_rollback_fixture("manual-rollback-save-failure", true, false);
        for entry in &prepared.moves {
            super::apply_manual_rollback_move(&game_root, "回档日志实例", &mods, &mut store, entry)
                .unwrap();
        }
        // 允许读取日志但禁止替换，制造文件已撤销、恢复进度却写不进去的真实错误。
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(mod_update_rollback_path(&game_root, "回档日志实例"))
            .unwrap();
        let result = recover_uncommitted_mod_update_transaction(&game_root, "回档日志实例", &mods);
        drop(locked);
        assert!(result.is_err());
        let saved = super::load_mod_update_rollback_store(&game_root, "回档日志实例").unwrap();
        assert_eq!(saved.active_manual_rollback.unwrap().moves.len(), 2);
        assert!(!mods.join(&record.new_file_name).exists());
        assert!(
            recover_uncommitted_mod_update_transaction(&game_root, "回档日志实例", &mods,).unwrap()
        );
        assert_eq!(
            std::fs::read(mods.join(&record.new_file_name)).unwrap(),
            b"new"
        );
        assert_eq!(
            std::fs::read(mods.join("old.jar.oaoi-old")).unwrap(),
            b"old"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 启动保留不可用的来源缓存和旧备份清理记录() {
        let name = "回档日志实例";
        let (root, game_root, mods, record, mut store, _) =
            manual_rollback_fixture("launch-pending-backup-cleanup", true, false);
        store.active_backup_deletion = Some(vec![super::StagedModBackupDeletion {
            file_name: record.old_backup_file_name,
            staged_name: format!(".oaoi-delete-{:032x}", 1),
            sha1: "0".repeat(40),
            file_identity: None,
        }]);
        super::save_mod_update_rollback_store_unlocked(&game_root, name, &store).unwrap();
        let update_cache = super::update_cache_path(&game_root, name);
        std::fs::create_dir_all(update_cache.parent().unwrap()).unwrap();
        let outside = root.join("外部缓存");
        std::fs::create_dir(&outside).unwrap();
        create_mod_test_junction(&update_cache, &outside);
        assert!(super::ensure_mod_update_paths_safe(&game_root, name, &mods).is_err());

        let log = super::mod_update_rollback_path(&game_root, name);
        let original = std::fs::read(&log).unwrap();
        assert!(!super::recover_uncommitted_mod_update_transaction_before_launch(
            &game_root, name, &mods,
        ).unwrap());
        assert_eq!(std::fs::read(&log).unwrap(), original);
        assert_eq!(std::fs::read(mods.join("old.jar")).unwrap(), b"new");
        assert_eq!(std::fs::read(mods.join("old.jar.oaoi-old")).unwrap(), b"old");
        std::fs::remove_dir(&update_cache).unwrap();
        assert!(super::recover_mod_update_transaction_for_read(
            &game_root, name, &mods, false,
        ).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 启动跳过其他目录的已提交来源但拒绝未完成文件事务() {
        let name = "回档日志实例";
        let (root, game_root, mods, _, mut store, _) =
            manual_rollback_fixture("launch-pending-source-owner", true, false);
        let mut previous_identity = store.instance_identity.clone().unwrap();
        previous_identity.file_id[0] ^= 1;
        store.instance_identity = Some(previous_identity.clone());
        store.pending_restored_sources = Some(super::PendingRestoredModSources {
            directory: previous_identity,
            sources: Vec::new(),
        });
        let log = super::mod_update_rollback_path(&game_root, name);
        let original = serde_json::to_vec(&store).unwrap();
        super::write_atomic_store_file(&log, &original).unwrap();
        assert!(super::recover_uncommitted_mod_update_transaction_before_launch(
            &game_root, name, &mods,
        ).is_ok());
        assert_eq!(std::fs::read(&log).unwrap(), original);

        store.active_manual_rollback = Some(super::ManualModRollbackTransaction { moves: Vec::new() });
        let uncommitted = serde_json::to_vec(&store).unwrap();
        super::write_atomic_store_file(&log, &uncommitted).unwrap();
        assert!(super::recover_uncommitted_mod_update_transaction_before_launch(
            &game_root, name, &mods,
        ).is_err());
        assert_eq!(std::fs::read(&log).unwrap(), uncommitted);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 已提交回档在缓存暂被占用后仍能恢复旧项目来源() {
        use std::os::windows::fs::OpenOptionsExt;

        let name = "回档日志实例";
        let (root, game_root, mods, mut record, mut store, _) =
            manual_rollback_fixture("manual-rollback-source-cache", true, false);
        let hash = crate::downloader::fs::hash_file_sha1(&mods.join(&record.old_backup_file_name))
            .unwrap();
        let cache = ModUpdateCache {
            version: UPDATE_CACHE_VERSION,
            name: name.to_string(),
            mc_version: "1.21.1".to_string(),
            loader: "fabric".to_string(),
            ..ModUpdateCache::default()
        };
        let cached = CachedModFile {
            file_name: record.old_file_name.clone(),
            rel: format!("mods/{}", record.old_file_name),
            size: 3,
            sha1: Some(hash.clone()),
            modrinth_project_id: Some("mr-alias".to_string()),
            modrinth_version_id: Some("test".to_string()),
            curseforge_project_id: Some(42),
            curseforge_file_id: Some(101),
            installed_project: Some(super::InstalledModProject {
                source: "curseforge".to_string(),
                project_id: "42".to_string(),
            }),
            ..CachedModFile::default()
        };
        record.old_sha1 = Some(hash.clone());
        record.old_source = super::rollback_source_snapshot(&cache, &cached, &hash);
        store.records[0] = record.clone();
        super::save_mod_update_rollback_store_unlocked(&game_root, name, &store).unwrap();
        save_update_cache(&game_root, name, &cache).unwrap();
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(super::update_cache_path(&game_root, name))
            .unwrap();
        let result = super::rollback_mod_updates_blocking(
            root.to_str().unwrap(), name, &test_instance_token(&game_root, name), vec![record.id],
            None,
        ).unwrap();
        assert_eq!(result.succeeded.len(), 1);
        assert!(result.cache_warning.is_some());
        assert_eq!(std::fs::read(mods.join("old.jar")).unwrap(), b"old");
        assert!(
            super::recover_uncommitted_mod_update_transaction_before_launch(
                &game_root, name, &mods,
            )
            .is_ok()
        );
        let cache = super::load_mod_update_rollback_store(&game_root, name).unwrap();
        assert!(cache.active_manual_rollback.is_none());
        assert!(cache.pending_restored_sources.is_some());
        assert!(cache.records.is_empty());
        let read =
            super::recover_mod_update_transaction_for_read(&game_root, name, &mods, false).unwrap();
        assert!(read.source_warning.is_some());
        let active = HashSet::from(["mods/old.jar".to_string()]);
        let verified = load_cached_installed_projects_by_file(&game_root, name, &active);
        assert_eq!(verified["mods/old.jar"], "cf:42");
        assert_eq!(
            super::load_export_mod_files(&game_root, name)
                .find(|file| file.rel == "mods/old.jar")
                .and_then(|file| file.curseforge_file_id),
            Some(101)
        );
        assert!(
            super::recover_uncommitted_mod_update_transaction_in_file_task(&game_root, name, &mods)
                .is_err()
        );
        assert!(super::load_mod_update_rollback_store(&game_root, name)
            .unwrap()
            .pending_restored_sources
            .is_some());
        drop(locked);

        assert!(recover_uncommitted_mod_update_transaction(&game_root, name, &mods).unwrap());
        let recovered = load_cached_installed_projects_by_file(&game_root, name, &active);
        assert_eq!(recovered["mods/old.jar"], "cf:42");
        assert!(!recover_uncommitted_mod_update_transaction(&game_root, name, &mods).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 批量回档部分文件占用只撤销失败条目() {
        use std::os::windows::fs::OpenOptionsExt;
        let (root, game_root, mods, first, mut store, _) =
            manual_rollback_fixture("manual-rollback-partial-failure", false, false);
        let old_backup = mods.join("second-old.jar.oaoi-old");
        let new_path = mods.join("second-new.jar");
        std::fs::write(&old_backup, b"second-old").unwrap();
        std::fs::write(&new_path, b"second-new").unwrap();
        let second = ModUpdateRollbackRecord {
            id: "second".to_string(),
            display_name: "被占用的 Mod".to_string(),
            old_file_name: "second-old.jar".to_string(),
            old_backup_file_name: "second-old.jar.oaoi-old".to_string(),
            old_sha1: None,
            old_source: None,
            new_file_name: "second-new.jar".to_string(),
            new_sha1: crate::downloader::fs::hash_file_sha1(&new_path).unwrap(),
            updated_at_ms: 0,
        };
        store.records.push(second.clone());
        super::save_mod_update_rollback_store_unlocked(&game_root, "回档日志实例", &store).unwrap();
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&old_backup)
            .unwrap();
        let result = super::rollback_mod_updates_blocking(
            root.to_str().unwrap(),
            "回档日志实例",
            &test_instance_token(&game_root, "回档日志实例"),
            vec![first.id, second.id.clone()],
            None,
        );
        drop(locked);
        let result = result.unwrap();
        assert_eq!(result.succeeded.len(), 1);
        assert_eq!(result.failed.len(), 1);
        assert_eq!(result.failed[0].id, second.id);
        assert_eq!(std::fs::read(mods.join("old.jar")).unwrap(), b"old");
        assert_eq!(std::fs::read(&old_backup).unwrap(), b"second-old");
        assert_eq!(std::fs::read(&new_path).unwrap(), b"second-new");
        assert!(!mods.join("second-old.jar").exists());
        let saved = super::load_mod_update_rollback_store(&game_root, "回档日志实例").unwrap();
        assert!(saved.active_manual_rollback.is_none());
        assert_eq!(saved.records.len(), 1);
        assert_eq!(saved.records[0].id, second.id);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 回档事务可以恢复到操作前状态() {
        let root = test_root("mod-rollback-file-transaction");
        std::fs::create_dir_all(&root).unwrap();
        let old_backup = root.join("old.jar.oaoi-old");
        let restored_old = root.join("old.jar");
        let displaced_new = root.join("new.jar.oaoi-old");
        let original_new = root.join("new.jar");
        std::fs::write(&restored_old, b"old-version").unwrap();
        std::fs::write(&displaced_new, b"new-version").unwrap();

        let mut swap = ModRollbackSwap {
            backup_path: old_backup.clone(),
            restore_path: restored_old.clone(),
            displaced: vec![(displaced_new.clone(), original_new.clone())],
            finished: false,
        };
        swap.rollback().unwrap();
        assert_eq!(std::fs::read(old_backup).unwrap(), b"old-version");
        assert_eq!(std::fs::read(original_new).unwrap(), b"new-version");
        assert!(!restored_old.exists());
        assert!(!displaced_new.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 回档恢复原缓存文件后仍失效旧更新计划() {
        let root = test_root("mod-rollback-refresh-cache");
        let game_root = root.join(".minecraft");
        let safe_name = "回档刷新实例";
        let mods_dir = crate::instance::version_dir(&game_root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let backup_path = mods_dir.join("old.jar.oaoi-old");
        let new_path = mods_dir.join("new.jar");
        std::fs::write(&backup_path, b"old").unwrap();
        std::fs::write(&new_path, b"new").unwrap();
        let mut old_entry = cached_mod_file(&backup_path, "old.jar");
        old_entry.modrinth_checked = true;
        old_entry.curseforge_checked = true;
        let cache = ModUpdateCache {
            version: UPDATE_CACHE_VERSION,
            plan_generation: "old-plan-generation".to_string(),
            name: safe_name.to_string(),
            mc_version: "1.21.1".to_string(),
            loader: "fabric".to_string(),
            checked_at: super::now_secs(),
            files: HashMap::from([("old.jar".to_string(), old_entry)]),
            updates: vec![test_update("old.jar", "new.jar")],
            ..ModUpdateCache::default()
        };
        save_update_cache(&game_root, safe_name, &cache).unwrap();
        save_mod_update_rollback_record(
            &game_root,
            safe_name,
            ModUpdateRollbackRecord {
                id: "old-to-new".to_string(),
                display_name: "回档模组".to_string(),
                old_file_name: "old.jar".to_string(),
                old_backup_file_name: "old.jar.oaoi-old".to_string(),
                old_sha1: None,
                old_source: None,
                new_file_name: "new.jar".to_string(),
                new_sha1: crate::downloader::fs::hash_file_sha1(&new_path).unwrap(),
                updated_at_ms: 1,
            },
        )
        .unwrap();
        let result = super::rollback_mod_updates_blocking(
            root.to_str().unwrap(),
            safe_name,
            &test_instance_token(&game_root, safe_name),
            vec!["old-to-new".to_string()],
            None,
        )
        .unwrap();
        assert_eq!(result.succeeded.len(), 1);
        let files = super::scan_local_mod_files(&game_root, safe_name, Some(&cache)).unwrap();
        assert!(!super::local_cache_changed(&cache, &files));
        let saved = super::load_update_cache(&game_root, safe_name).unwrap();
        assert_eq!(saved.checked_at, 0);
        assert!(saved.updates.is_empty());
        assert!(saved.plan_generation.is_empty());
        write_mod_runtime(&game_root, safe_name);
        let view = super::read_mod_update_cache_view(
            root.to_str().unwrap(),
            safe_name,
            "1.21.1",
            "fabric",
            &test_instance_token(&game_root, safe_name),
        )
        .unwrap();
        assert!(view.stale);
        assert!(view.updates.is_empty());
        assert_eq!(std::fs::read(mods_dir.join("old.jar")).unwrap(), b"old");
        assert!(!new_path.exists());
        assert_eq!(
            root.canonicalize().unwrap().parent().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线换版后拒绝过期回档并保留备份与记录() {
        let root = test_root("mod-rollback-stale-online-version");
        let game_root = root.join(".minecraft");
        let safe_name = "过期回档实例";
        let mods_dir = crate::instance::version_dir(&game_root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let old_backup = mods_dir.join("v1.jar.oaoi-old");
        let previous = mods_dir.join("v2.jar");
        let current = mods_dir.join("v3.jar");
        std::fs::write(&old_backup, b"v1").unwrap();
        std::fs::write(&previous, b"v2").unwrap();
        std::fs::write(&current, b"v3").unwrap();
        let record = ModUpdateRollbackRecord {
            id: "v1-to-v2".to_string(),
            display_name: "测试 Mod".to_string(),
            old_file_name: "v1.jar".to_string(),
            old_backup_file_name: "v1.jar.oaoi-old".to_string(),
            old_sha1: None,
            old_source: None,
            new_file_name: "v2.jar".to_string(),
            new_sha1: crate::downloader::fs::hash_file_sha1(&previous).unwrap(),
            updated_at_ms: 1,
        };
        save_mod_update_rollback_record(&game_root, safe_name, record).unwrap();

        let transaction_id = begin_online_mod_transaction(&game_root, safe_name).unwrap();
        let previous_backup = prepare_online_mod_replacement(
            &game_root,
            safe_name,
            &transaction_id,
            &previous,
            &current,
            &crate::downloader::fs::hash_file_sha1(&current).unwrap(),
            true,
        )
        .unwrap();
        std::fs::rename(&previous, &previous_backup).unwrap();
        commit_online_mod_transaction(&game_root, safe_name, &transaction_id).unwrap();
        let record_path = mod_update_rollback_path(&game_root, safe_name);
        let saved_record = std::fs::read(&record_path).unwrap();

        let result = super::rollback_mod_updates_blocking(
            root.to_string_lossy().as_ref(),
            safe_name,
            &test_instance_token(&game_root, safe_name),
            vec!["v1-to-v2".to_string()],
            None,
        )
        .unwrap();

        assert!(result.succeeded.is_empty());
        assert_eq!(result.failed.len(), 1);
        assert!(result.failed[0].error.contains("预期新版文件不存在"));
        assert_eq!(result.remaining_records.len(), 1);
        assert_eq!(result.remaining_records[0].id, "v1-to-v2");
        assert_eq!(std::fs::read(old_backup).unwrap(), b"v1");
        assert_eq!(std::fs::read(current).unwrap(), b"v3");
        assert_eq!(std::fs::read(record_path).unwrap(), saved_record);
        assert!(!mods_dir.join("v1.jar").exists());
        assert!(!previous.exists());
        assert!(!previous_backup.exists());
        assert_eq!(std::fs::read_dir(&mods_dir).unwrap().count(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 回档支持同名及异名新版并能撤销文件交换() {
        for new_file_name in ["old.jar", "new.jar"] {
            let root = test_root("mod-rollback-valid-swap");
            std::fs::create_dir_all(&root).unwrap();
            let old_backup = root.join("old.jar.oaoi-old");
            let old_restore = root.join("old.jar");
            let new_path = root.join(new_file_name);
            std::fs::write(&old_backup, b"old-version").unwrap();
            std::fs::write(&new_path, b"new-version").unwrap();
            let record = ModUpdateRollbackRecord {
                id: "valid-swap".to_string(),
                display_name: "测试 Mod".to_string(),
                old_file_name: "old.jar".to_string(),
                old_backup_file_name: "old.jar.oaoi-old".to_string(),
                old_sha1: None,
                old_source: None,
                new_file_name: new_file_name.to_string(),
                new_sha1: crate::downloader::fs::hash_file_sha1(&new_path).unwrap(),
                updated_at_ms: 1,
            };

            let mut swap = super::rollback_single_mod_update(&root, &record).unwrap();
            assert_eq!(std::fs::read(&old_restore).unwrap(), b"old-version");
            assert!(!old_backup.exists());
            assert_eq!(swap.displaced.len(), 1);
            assert_eq!(std::fs::read(&swap.displaced[0].0).unwrap(), b"new-version");
            swap.rollback().unwrap();
            assert_eq!(std::fs::read(&old_backup).unwrap(), b"old-version");
            assert_eq!(std::fs::read(&new_path).unwrap(), b"new-version");
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);

            let mut swap = super::rollback_single_mod_update(&root, &record).unwrap();
            swap.commit();
            assert_eq!(std::fs::read(&old_restore).unwrap(), b"old-version");
            assert_eq!(std::fs::read(&swap.displaced[0].0).unwrap(), b"new-version");
            if new_path != old_restore {
                assert!(!new_path.exists());
            }
            assert!(!old_backup.exists());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 回档识别启停后的新版且恢复旧版时保留当前状态() {
        for initially_disabled in [false, true] {
            for same_name in [false, true] {
                let root = test_root("mod-rollback-toggled");
                std::fs::create_dir_all(&root).unwrap();
                let old_name = if initially_disabled {
                    "old.jar.disabled"
                } else {
                    "old.jar"
                };
                let new_base = if same_name { "old.jar" } else { "new.jar" };
                let recorded_name = if initially_disabled {
                    format!("{}.disabled", new_base)
                } else {
                    new_base.to_string()
                };
                let actual_name = if initially_disabled {
                    new_base.to_string()
                } else {
                    format!("{}.disabled", new_base)
                };
                let restored_name = if initially_disabled {
                    "old.jar"
                } else {
                    "old.jar.disabled"
                };
                let backup = root.join(format!("{}.oaoi-old", old_name));
                let actual = root.join(&actual_name);
                std::fs::write(&backup, b"old-version").unwrap();
                std::fs::write(&actual, b"new-version").unwrap();
                let record = ModUpdateRollbackRecord {
                    id: "toggled".to_string(),
                    display_name: "测试 Mod".to_string(),
                    old_file_name: old_name.to_string(),
                    old_backup_file_name: backup
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    old_sha1: None,
                    old_source: None,
                    new_file_name: recorded_name,
                    new_sha1: crate::downloader::fs::hash_file_sha1(&actual).unwrap(),
                    updated_at_ms: 1,
                };
                let mut swap = super::rollback_single_mod_update(&root, &record).unwrap();
                assert_eq!(
                    std::fs::read(root.join(restored_name)).unwrap(),
                    b"old-version"
                );
                swap.rollback().unwrap();
                assert_eq!(std::fs::read(&actual).unwrap(), b"new-version");
                assert_eq!(std::fs::read(&backup).unwrap(), b"old-version");
                let mut swap = super::rollback_single_mod_update(&root, &record).unwrap();
                swap.commit();
                assert_eq!(
                    std::fs::read(root.join(restored_name)).unwrap(),
                    b"old-version"
                );
                assert!(!root.join(old_name).exists());
                let absolute = root.canonicalize().unwrap();
                assert_eq!(
                    absolute.parent(),
                    Some(std::env::temp_dir().canonicalize().unwrap().as_path())
                );
                std::fs::remove_dir_all(absolute).unwrap();
            }
        }
    }

    #[test]
    fn 启停后的回档仍拒绝内容变化缺少哈希和双状态文件() {
        for conflict in ["modified", "missing-hash", "both-states"] {
            let root = test_root("mod-rollback-toggled-conflict");
            std::fs::create_dir_all(&root).unwrap();
            let backup = root.join("old.jar.oaoi-old");
            let actual = root.join("new.jar.disabled");
            std::fs::write(&backup, b"old-version").unwrap();
            std::fs::write(&actual, b"new-version").unwrap();
            let new_sha1 = match conflict {
                "modified" => "wrong-hash".to_string(),
                "missing-hash" => String::new(),
                _ => crate::downloader::fs::hash_file_sha1(&actual).unwrap(),
            };
            if conflict == "both-states" {
                std::fs::write(root.join("new.jar"), b"new-version").unwrap();
            }
            let record = ModUpdateRollbackRecord {
                id: "conflict".to_string(),
                display_name: "测试 Mod".to_string(),
                old_file_name: "old.jar".to_string(),
                old_backup_file_name: "old.jar.oaoi-old".to_string(),
                old_sha1: None,
                old_source: None,
                new_file_name: "new.jar".to_string(),
                new_sha1,
                updated_at_ms: 1,
            };
            assert!(super::rollback_single_mod_update(&root, &record).is_err());
            assert_eq!(std::fs::read(&actual).unwrap(), b"new-version");
            assert_eq!(std::fs::read(&backup).unwrap(), b"old-version");
            assert!(!root.join("old.jar").exists());
            assert!(!root.join("old.jar.disabled").exists());
            let absolute = root.canonicalize().unwrap();
            assert_eq!(
                absolute.parent(),
                Some(std::env::temp_dir().canonicalize().unwrap().as_path())
            );
            std::fs::remove_dir_all(absolute).unwrap();
        }
    }

    #[test]
    fn 回档拒绝路径类型冲突和新版内容变化且不移动文件() {
        for conflict in ["new-directory", "restore-directory", "new-modified"] {
            let root = test_root("mod-rollback-invalid-current");
            std::fs::create_dir_all(&root).unwrap();
            let old_backup = root.join("old.jar.oaoi-old");
            let old_restore = root.join("old.jar");
            let new_path = root.join("new.jar");
            std::fs::write(&old_backup, b"old-version").unwrap();
            if conflict == "new-directory" {
                std::fs::create_dir(&new_path).unwrap();
                std::fs::write(new_path.join("keep.txt"), b"keep").unwrap();
            } else {
                std::fs::write(&new_path, b"new-version").unwrap();
            }
            if conflict == "restore-directory" {
                std::fs::create_dir(&old_restore).unwrap();
                std::fs::write(old_restore.join("keep.txt"), b"keep").unwrap();
            }
            let record = ModUpdateRollbackRecord {
                id: "invalid-current".to_string(),
                display_name: "测试 Mod".to_string(),
                old_file_name: "old.jar".to_string(),
                old_backup_file_name: "old.jar.oaoi-old".to_string(),
                old_sha1: None,
                old_source: None,
                new_file_name: "new.jar".to_string(),
                new_sha1: if conflict == "restore-directory" {
                    crate::downloader::fs::hash_file_sha1(&new_path).unwrap()
                } else {
                    "unexpected-sha1".to_string()
                },
                updated_at_ms: 1,
            };

            let error = super::rollback_single_mod_update(&root, &record)
                .err()
                .unwrap();
            let expected_error = match conflict {
                "new-directory" => "检查预期新版路径失败",
                "restore-directory" => "检查旧版恢复路径失败",
                _ => "新版文件已被修改",
            };
            assert!(error.contains(expected_error));
            assert_eq!(std::fs::read(&old_backup).unwrap(), b"old-version");
            if conflict == "new-directory" {
                assert_eq!(std::fs::read(new_path.join("keep.txt")).unwrap(), b"keep");
            } else {
                assert_eq!(std::fs::read(&new_path).unwrap(), b"new-version");
            }
            if conflict == "restore-directory" {
                assert_eq!(
                    std::fs::read(old_restore.join("keep.txt")).unwrap(),
                    b"keep"
                );
                assert_eq!(std::fs::read_dir(&root).unwrap().count(), 3);
            } else {
                assert!(!old_restore.exists());
                assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
            }
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 自动恢复拒绝摘要相同但文件身份不同的备份() {
        let root = test_root("mod-recovery-replaced-backup");
        std::fs::create_dir_all(&root).unwrap();
        let backup = root.join("mod.jar.oaoi-old");
        let original = root.join("mod.jar");
        std::fs::write(&backup, b"same content").unwrap();
        let old = super::mod_file_snapshot(
            &backup, &mut std::fs::File::open(&backup).unwrap(), None,
        ).unwrap();
        let moved = root.join("original-backup.jar");
        std::fs::rename(&backup, &moved).unwrap();
        std::fs::write(&backup, b"same content").unwrap();
        assert!(super::restore_verified_mod_backup(&backup, &original, &old).is_err());
        assert!(!original.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"same content");
        assert_eq!(std::fs::read(moved).unwrap(), b"same content");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 撤销批量更新保留原地改写的外部内容() {
        let root = test_root("mod-update-in-place-conflict");
        std::fs::create_dir_all(&root).unwrap();
        let old = root.join("old.jar");
        let dest = root.join("new.jar");
        let temp = root.join("new.tmp");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&temp, b"new").unwrap();
        let digest = crate::downloader::fs::hash_file_sha1(&temp).unwrap();
        let mut staged = replace_downloaded_file_with_backup(&temp, &dest, &old,
            &root.join("old.jar.oaoi-old"), &digest, &super::mod_file_snapshot(&old, &mut std::fs::File::open(&old).unwrap(), None).unwrap()).unwrap();
        std::fs::write(&dest, b"external edit").unwrap();
        assert!(staged.rollback().is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"external edit");
        assert_eq!(std::fs::read(&old).unwrap(), b"old");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 批量替换中途失败会恢复已暂存文件() {
        let root = test_root("mod-update-batch-transaction");
        std::fs::create_dir_all(&root).unwrap();
        let first_old = root.join("first.jar");
        let first_new = root.join("first-new.jar");
        let first_temp = root.join("first.tmp");
        let second_old = root.join("second.jar");
        let second_new = root.join("second-new.jar");
        std::fs::write(&first_old, b"first-old").unwrap();
        std::fs::write(&first_temp, b"first-new").unwrap();
        std::fs::write(&second_old, b"second-old").unwrap();

        let staged = vec![replace_downloaded_file_with_backup(
            &first_temp,
            &first_new,
            &first_old,
            &root.join("first.jar.oaoi-old"),
            &crate::downloader::fs::hash_file_sha1(&first_temp).unwrap(),
            &super::mod_file_snapshot(&first_old, &mut std::fs::File::open(&first_old).unwrap(), None).unwrap(),
        )
        .unwrap()];
        let missing_temp = root.join("missing.tmp");
        assert!(replace_downloaded_file_with_backup(
            &missing_temp,
            &second_new,
            &second_old,
            &root.join("second.jar.oaoi-old"),
            "",
            &super::mod_file_snapshot(&second_old, &mut std::fs::File::open(&second_old).unwrap(), None).unwrap(),
        )
        .is_err());
        drop(staged);

        assert_eq!(std::fs::read(first_old).unwrap(), b"first-old");
        assert_eq!(std::fs::read(second_old).unwrap(), b"second-old");
        assert!(!first_new.exists());
        assert!(!second_new.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 替换前旧文件变化会中止更新() {
        let root = test_root("mod-update-old-file-changed");
        let mods_dir = root.join("mods");
        let temp_dir = root.join("temp");
        std::fs::create_dir_all(&mods_dir).unwrap();
        std::fs::create_dir_all(&temp_dir).unwrap();
        let old_path = mods_dir.join("old.jar");
        std::fs::write(&old_path, b"old").unwrap();
        let pending = test_pending_update(&mods_dir, &temp_dir, 0, "old.jar", "new.jar");
        std::fs::write(&pending.temp_path, b"new").unwrap();
        let mut cache = ModUpdateCache::default();
        cache.files.insert(
            mod_cache_key("old.jar"),
            cached_mod_file(&old_path, "old.jar"),
        );
        let prepared = prepare_staged_mod_update(&cache, &pending, None).unwrap();

        std::fs::write(&old_path, b"bad").unwrap();
        let error = apply_prepared_mod_update(&pending, prepared)
            .err()
            .unwrap();

        assert!(error.contains("发生变化"));
        assert_eq!(std::fs::read(&old_path).unwrap(), b"bad");
        assert!(!mods_dir.join("new.jar").exists());
        assert!(pending.temp_path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 替换前临时文件同大小同时间篡改也会中止更新() {
        let root = test_root("mod-update-temp-file-changed");
        let mods_dir = root.join("mods");
        let temp_dir = root.join("temp");
        std::fs::create_dir_all(&mods_dir).unwrap();
        std::fs::create_dir_all(&temp_dir).unwrap();
        let old_path = mods_dir.join("old.jar");
        std::fs::write(&old_path, b"old").unwrap();
        let pending = test_pending_update(&mods_dir, &temp_dir, 0, "old.jar", "new.jar");
        std::fs::write(&pending.temp_path, b"new").unwrap();
        let mut cache = ModUpdateCache::default();
        cache.files.insert(
            mod_cache_key("old.jar"),
            cached_mod_file(&old_path, "old.jar"),
        );
        let prepared = prepare_staged_mod_update(&cache, &pending, None).unwrap();
        let original_modified = std::fs::metadata(&pending.temp_path)
            .unwrap()
            .modified()
            .unwrap();

        std::fs::write(&pending.temp_path, b"bad").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&pending.temp_path)
            .unwrap()
            .set_modified(original_modified)
            .unwrap();
        let tampered_metadata = std::fs::metadata(&pending.temp_path).unwrap();
        assert_eq!(tampered_metadata.len(), prepared.temp_size);
        assert_eq!(
            tampered_metadata
                .modified()
                .ok()
                .map(system_time_ms)
                .unwrap_or_default(),
            prepared.temp_modified_ms
        );

        let error = apply_prepared_mod_update(&pending, prepared)
            .err()
            .unwrap();
        assert!(error.contains("临时文件在准备后发生变化"));
        assert_eq!(std::fs::read(&old_path).unwrap(), b"old");
        assert!(!mods_dir.join("old.jar.oaoi-old").exists());
        assert!(!mods_dir.join("new.jar").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 实例回档恢复可以重建缺失的存储目录() {
        let root = test_root("restore-rollback-parent");
        std::fs::create_dir_all(&root).unwrap();
        let name = "新存储布局实例";
        let rollback = mod_update_rollback_path(&root, name);
        assert!(!rollback.parent().unwrap().exists());

        super::restore_instance_rollback_data(&root, name, b"rollback data").unwrap();

        assert_eq!(std::fs::read(&rollback).unwrap(), b"rollback data");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 移动实例失败会保留内容并恢复原始回档字节() {
        let root = test_root("delete-partial-failure");
        let name = "删除失败实例";
        let inst_dir = crate::instance::version_dir(&root, name);
        std::fs::create_dir_all(&inst_dir).unwrap();
        let world = inst_dir.join("保留的存档.dat");
        std::fs::write(&world, b"saved world").unwrap();
        let rollback = mod_update_rollback_path(&root, name);
        std::fs::create_dir_all(rollback.parent().unwrap()).unwrap();
        let original = b"\xff{ damaged rollback";
        std::fs::write(&rollback, original).unwrap();
        let staged = super::staged_instance_mod_state_path(&root, name);

        let error = super::retire_instance_with_mod_update_state(&root, name, &test_instance_token(&root, name), |_| {
            assert!(!rollback.exists());
            assert!(staged.is_file());
            assert!(world.is_file());
            Err("文件占用".to_string())
        })
        .unwrap_err();

        assert!(error.contains("文件占用"));
        assert_eq!(std::fs::read(&rollback).unwrap(), original);
        assert_eq!(std::fs::read(&world).unwrap(), b"saved world");
        assert!(inst_dir.is_dir());
        assert!(!staged.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 已移出的实例清理遇到占用时报告实际残留位置() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = test_root("delete-locked-file");
        let name = "待清理实例";
        let original = crate::instance::version_dir(&root, name);
        std::fs::create_dir_all(original.join("saves")).unwrap();
        let save = std::path::Path::new("saves").join("存档.dat");
        std::fs::write(original.join(&save), b"saved world").unwrap();

        let (retired, state_warning) =
            super::retire_instance_with_mod_update_state(&root, name, &test_instance_token(&root, name), |path| {
                crate::instance::retain_instance_directory(&root, path, name, "deleted-instances")
            })
            .unwrap();
        assert!(state_warning.is_none());
        assert!(!original.exists());
        assert_eq!(std::fs::read(retired.join(&save)).unwrap(), b"saved world");

        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(retired.join(&save))
            .unwrap();
        let error = super::cleanup_retired_instance(&retired).unwrap_err();
        assert_eq!(error.path, retired);
        assert!(error.message.contains("清理剩余文件失败"));
        assert!(retired.join(&save).is_file());
        assert!(!original.exists());

        let entries = super::list_retired_instances_in(&root).unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.name.as_deref(), Some(name));
        assert_eq!(entry.path, crate::instance::explorer_path(&retired));
        drop(locked);
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("new-instance.txt"), b"keep").unwrap();
        assert!(super::retry_retired_instance_cleanup_in(&root, &entry.id, None).is_err());
        super::retry_retired_instance_cleanup_in(&root, &entry.id, Some(name)).unwrap();
        assert!(super::list_retired_instances_in(&root).unwrap().is_empty());
        assert_eq!(
            std::fs::read(original.join("new-instance.txt")).unwrap(),
            b"keep"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn 两个损坏实例可保留移出并安全还原存档和回档() {
        let workspace = test_root("isolate-damaged-instance");
        let root = workspace.join(".minecraft");
        let game_dir = root.to_string_lossy();
        let name = "损坏的资料";
        let source = crate::instance::version_dir(&root, name);
        let other = crate::instance::version_dir(&root, "另一损坏实例");
        std::fs::create_dir_all(source.join("saves")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(source.join(format!("{name}.json")), b"{ missing").unwrap();
        std::fs::write(other.join("另一损坏实例.json"), b"{ incomplete").unwrap();
        std::fs::write(source.join("saves").join("level.dat"), b"world data").unwrap();
        let rollback = mod_update_rollback_path(&root, name);
        std::fs::create_dir_all(rollback.parent().unwrap()).unwrap();
        std::fs::write(&rollback, b"original rollback content").unwrap();
        let identity = test_instance_token(&root, name);
        assert!(crate::instance::delete_version(game_dir.to_string(), name.into(), identity.clone())
            .await.unwrap_err().contains("无法确认版本依赖"));
        crate::instance::isolate_damaged_instance(game_dir.to_string(), name.into(), identity.clone())
            .await.unwrap();
        assert!(!source.exists());
        assert!(other.is_dir());
        let records = super::list_retired_instances_in(&root).unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.restore_identity.as_deref(), Some(identity.as_str()));
        assert!(super::retry_retired_instance_cleanup_in(&root, &record.id, Some(name)).is_err());

        std::fs::create_dir(&source).unwrap();
        let new_file = source.join("replacement.txt");
        std::fs::write(&new_file, b"untouched").unwrap();
        assert!(super::restore_isolated_instance_in(&game_dir, &record.id, name, &identity).is_err());
        assert_eq!(std::fs::read(&new_file).unwrap(), b"untouched");
        std::fs::remove_file(new_file).unwrap();
        std::fs::remove_dir(&source).unwrap();
        assert_eq!(super::restore_isolated_instance_in(&game_dir, &record.id, name, &identity).unwrap(), None);
        assert_eq!(std::fs::read(source.join("saves").join("level.dat")).unwrap(), b"world data");
        assert_eq!(std::fs::read(rollback).unwrap(), b"original rollback content");
        assert!(super::list_retired_instances_in(&root).unwrap().is_empty());
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 待清理实例各自持有跨进程文件锁() {
        let root = test_root("independent-retired-instance-locks");
        let source = crate::instance::version_dir(&root, "待清理");
        std::fs::create_dir_all(&source).unwrap();
        let retired = crate::instance::retain_instance_directory(
            &root, &source, "待清理", super::RETIRED_INSTANCES_SUBDIR,
        ).unwrap();
        let id = super::retained_instance_group_id(&retired).unwrap();
        let other_lock = super::retained_group_lock(
            &root, super::RETIRED_INSTANCES_SUBDIR, &"1".repeat(32),
        );
        super::with_retained_instance_lock(other_lock, || {
            super::retry_retired_instance_cleanup_in(&root, id, Some("待清理"))
        }).unwrap();
        assert!(!retired.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 旧缓存和已绑定缓存都不会传给同名重建实例() {
        for legacy in [false, true] {
            let (root, cache) = test_fresh_mod_cache("delete-rebuild-source-cache");
            let name = cache.name.as_str();
            let path = super::update_cache_path(&root, name);
            if legacy {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
            } else {
                save_update_cache(&root, name, &cache).unwrap();
            }
            assert!(super::load_update_cache(&root, name).is_some());
            let (_, warning) =
                super::retire_instance_with_mod_update_state(&root, name, &test_instance_token(&root, name), |source| {
                    crate::instance::retain_instance_directory(
                        &root,
                        source,
                        name,
                        "deleted-instances",
                    )
                })
                .unwrap();
            assert!(warning.is_none());
            assert!(super::load_update_cache(&root, name).is_none());

            let mods_dir = crate::instance::version_dir(&root, name).join("mods");
            std::fs::create_dir_all(&mods_dir).unwrap();
            for file in cache.files.values() {
                std::fs::write(mods_dir.join(&file.file_name), b"original").unwrap();
            }
            assert!(super::read_mod_update_cache_data(&root, name)
                .unwrap()
                .is_none());
            assert!(super::load_update_cache(&root, name).is_none());
            assert!(path.is_file());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 删除迁移中断后回档列表会恢复事务并保留冲突文件() {
        for (external_exists, conflict) in [(false, false), (true, false), (true, true)] {
            let root = test_root("delete-crash-recovery");
            let game_root = root.join(".minecraft");
            let name = "迁移中断实例";
            let mods_dir = crate::instance::version_dir(&game_root, name).join("mods");
            std::fs::create_dir_all(&mods_dir).unwrap();

            let transaction = begin_online_mod_transaction(&game_root, name).unwrap();
            let download = root.join("download.tmp");
            let new_mod = mods_dir.join("new.jar");
            std::fs::write(&download, b"uncommitted mod").unwrap();
            let sha1 = crate::downloader::fs::hash_file_sha1(&download).unwrap();
            super::prepare_online_file_creation(&game_root, name, &transaction, &new_mod, &sha1)
                .unwrap();
            std::fs::rename(download, &new_mod).unwrap();

            let rollback = mod_update_rollback_path(&game_root, name);
            let staged = super::staged_instance_mod_state_path(&game_root, name);
            std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
            let staged_data = serde_json::to_vec(&super::InstanceDeletionModState {
                format: super::INSTANCE_DELETE_STATE_FORMAT.to_string(),
                identity: super::instance_directory_identity(mods_dir.parent().unwrap()).unwrap(),
                instance_name: None,
                rollback_data: std::fs::read(&rollback).unwrap(),
            })
            .unwrap();
            std::fs::write(&staged, &staged_data).unwrap();
            if conflict {
                super::with_mod_update_rollback_store(&game_root, name, |store| {
                    store.active_transaction = None;
                    Ok(())
                })
                .unwrap();
            } else if !external_exists {
                std::fs::remove_file(&rollback).unwrap();
            }
            let external_data = std::fs::read(&rollback).ok();

            let read = load_mod_update_rollback_store(&game_root, name).unwrap();
            assert_eq!(
                read.active_transaction
                    .as_ref()
                    .map(|state| state.id.as_str()),
                (external_exists && !conflict).then_some(transaction.as_str())
            );
            assert_eq!(std::fs::read(&rollback).ok(), external_data);
            assert_eq!(std::fs::read(&staged).unwrap(), staged_data);
            assert!(new_mod.is_file());

            let result = super::list_mod_update_rollbacks_blocking(
                &root.to_string_lossy(), name, &test_instance_token(&game_root, name),
            );
            if conflict {
                assert!(matches!(result, Err(error) if error.contains("与现有 Mod 事务冲突")));
                assert_eq!(std::fs::read(&rollback).ok(), external_data);
                assert_eq!(std::fs::read(&staged).unwrap(), staged_data);
                assert_eq!(std::fs::read(&new_mod).unwrap(), b"uncommitted mod");
            } else {
                assert!(result.unwrap().is_empty());
                assert!(rollback.is_file());
                let recovered = load_mod_update_rollback_store(&game_root, name).unwrap();
                assert!(recovered.active_transaction.is_none());
                assert!(!staged.exists());
                assert!(!new_mod.exists());
            }
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 删除实例拒绝覆盖未知恢复文件和不同的回档记录() {
        for conflict in [false, true] {
            let root = test_root("delete-state-conflict");
            let name = "文件冲突实例";
            let inst_dir = crate::instance::version_dir(&root, name);
            std::fs::create_dir_all(&inst_dir).unwrap();
            begin_online_mod_transaction(&root, name).unwrap();
            let rollback = mod_update_rollback_path(&root, name);
            let original = std::fs::read(&rollback).unwrap();
            let staged = super::staged_instance_mod_state_path(&root, name);
            std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
            let staged_data = if conflict {
                serde_json::to_vec(&super::InstanceDeletionModState {
                    format: super::INSTANCE_DELETE_STATE_FORMAT.to_string(),
                    identity: super::instance_directory_identity(&inst_dir).unwrap(),
                    instance_name: None,
                    rollback_data: b"another transaction".to_vec(),
                })
                .unwrap()
            } else {
                b"user-owned file".to_vec()
            };
            std::fs::write(&staged, &staged_data).unwrap();

            let result = super::retire_instance_with_mod_update_state(&root, name, &test_instance_token(&root, name), |_| {
                panic!("恢复文件冲突时不能开始删除实例")
            });

            assert!(result.is_err());
            assert_eq!(std::fs::read(&rollback).unwrap(), original);
            assert_eq!(std::fs::read(&staged).unwrap(), staged_data);
            assert!(inst_dir.is_dir());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 删除恢复记录不会写入同名重建目录() {
        let root = test_root("delete-state-recreated");
        let game_root = root.join(".minecraft");
        let name = "同名重建";
        let instance = crate::instance::version_dir(&game_root, name);
        let mods = instance.join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        let state_path = super::staged_instance_mod_state_path(&game_root, name);
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(
            &state_path,
            serde_json::to_vec(&super::InstanceDeletionModState {
                format: super::INSTANCE_DELETE_STATE_FORMAT.to_string(),
                identity: super::instance_directory_identity(&instance).unwrap(),
                instance_name: None,
                rollback_data: serde_json::to_vec(&super::empty_mod_update_rollback_store())
                    .unwrap(),
            })
            .unwrap(),
        )
        .unwrap();

        std::fs::rename(&instance, instance.with_file_name("原目录")).unwrap();
        std::fs::create_dir_all(&mods).unwrap();
        assert!(recover_uncommitted_mod_update_transaction(&game_root, name, &mods).unwrap());
        assert!(!state_path.exists());
        assert!(!mod_update_rollback_path(&game_root, name).exists());
        let absolute = root.canonicalize().unwrap();
        assert_eq!(
            absolute.parent(),
            Some(std::env::temp_dir().canonicalize().unwrap().as_path())
        );
        std::fs::remove_dir_all(absolute).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 在线创建事务兼容既有下载目录的大小写() {
        let root = test_root("online-directory-case");
        let name = "目录大小写实例";
        let instance_dir = crate::instance::version_dir(&root, name);
        for directory in ["Mods", "ResourcePacks", "ShaderPacks"] {
            std::fs::create_dir_all(instance_dir.join(directory)).unwrap();
        }
        let seed = root.join("content");
        std::fs::write(&seed, b"new content").unwrap();
        let sha1 = crate::downloader::fs::hash_file_sha1(&seed).unwrap();
        let transaction = begin_online_mod_transaction(&root, name).unwrap();
        for directory in ["mods", "resourcepacks", "shaderpacks"] {
            let path = instance_dir.join(directory).join("new.jar");
            super::prepare_online_file_creation(&root, name, &transaction, &path, &sha1).unwrap();
            std::fs::write(path, b"new content").unwrap();
        }
        assert!(recover_uncommitted_mod_update_transaction(
            &root,
            name,
            &instance_dir.join("mods")
        )
        .unwrap());
        for directory in ["Mods", "ResourcePacks", "ShaderPacks"] {
            assert_eq!(
                std::fs::read_dir(instance_dir.join(directory))
                    .unwrap()
                    .count(),
                0
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线创建记录预写未发布也能恢复且拒绝越界路径() {
        let root = test_root("online-creation-prewrite");
        let name = "创建预写实例";
        let instance_dir = crate::instance::version_dir(&root, name);
        let mods_dir = instance_dir.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let existing = mods_dir.join("existing.jar");
        std::fs::write(&existing, b"existing").unwrap();
        let hash = crate::downloader::fs::hash_file_sha1(&existing).unwrap();
        let transaction = begin_online_mod_transaction(&root, name).unwrap();
        for target in [
            existing.clone(),
            root.join("other.jar"),
            instance_dir.join("saves/world.dat"),
            mods_dir.join("../other.jar"),
        ] {
            assert!(
                super::prepare_online_file_creation(&root, name, &transaction, &target, &hash)
                    .is_err()
            );
        }
        let target = mods_dir.join("new.jar");
        super::prepare_online_file_creation(&root, name, &transaction, &target, &hash).unwrap();
        assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).unwrap());
        assert_eq!(std::fs::read(existing).unwrap(), b"existing");
        assert!(!target.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 版本九无创建字段的在线事务仍可恢复() {
        let root = test_root("online-v9-recovery");
        let name = "旧日志兼容实例";
        let mods_dir = crate::instance::version_dir(&root, name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let target = mods_dir.join("same.jar");
        let staged = mods_dir.join("new.part");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        let hash = crate::downloader::fs::hash_file_sha1(&staged).unwrap();
        let transaction = begin_online_mod_transaction(&root, name).unwrap();
        let backup = prepare_online_mod_replacement(
            &root,
            name,
            &transaction,
            &target,
            &target,
            &hash,
            false,
        )
        .unwrap();
        std::fs::rename(&target, &backup).unwrap();
        std::fs::rename(&staged, &target).unwrap();
        let path = mod_update_rollback_path(&root, name);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json["version"] = serde_json::json!(9);
        json["activeTransaction"]
            .as_object_mut()
            .unwrap()
            .remove("createdFiles");
        std::fs::write(path, serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).unwrap());
        assert_eq!(std::fs::read(target).unwrap(), b"old");
        assert!(!backup.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 创建日志目录被替换时拒绝删除外部文件() {
        let root = test_root("online-creation-directory-conflict");
        let name = "目录冲突实例";
        let mods_dir = crate::instance::version_dir(&root, name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let source = mods_dir.join("source.part");
        let target = mods_dir.join("new.jar");
        std::fs::write(&source, b"new").unwrap();
        let hash = crate::downloader::fs::hash_file_sha1(&source).unwrap();
        let transaction = begin_online_mod_transaction(&root, name).unwrap();
        super::prepare_online_file_creation(&root, name, &transaction, &target, &hash).unwrap();
        std::fs::rename(source, &target).unwrap();
        let path = mod_update_rollback_path(&root, name);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json["activeTransaction"]["createdFiles"][0]["subDir"] = serde_json::json!("../outside");
        std::fs::write(path, serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).is_err());
        assert_eq!(std::fs::read(target).unwrap(), b"new");
        assert!(load_mod_update_rollback_store(&root, name)
            .unwrap()
            .active_transaction
            .is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线事务预写后未改文件可以自动恢复() {
        let root = test_root("online-prewrite-recovery");
        let safe_name = "在线预写恢复";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let old_path = mods_dir.join("old.jar");
        let new_path = mods_dir.join("new.jar");
        std::fs::write(&old_path, b"old").unwrap();
        std::fs::write(&new_path, b"new").unwrap();
        let new_sha1 = crate::downloader::fs::hash_file_sha1(&new_path).unwrap();
        let transaction_id = begin_online_mod_transaction(&root, safe_name).unwrap();
        prepare_online_mod_replacement(
            &root,
            safe_name,
            &transaction_id,
            &old_path,
            &new_path,
            &new_sha1,
            true,
        )
        .unwrap();

        assert!(recover_uncommitted_mod_update_transaction(&root, safe_name, &mods_dir).unwrap());
        assert_eq!(std::fs::read(&old_path).unwrap(), b"old");
        assert_eq!(std::fs::read(&new_path).unwrap(), b"new");
        assert!(load_mod_update_rollback_store(&root, safe_name)
            .unwrap()
            .active_transaction
            .is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线事务旧文件已备份可以自动恢复() {
        let root = test_root("online-backup-recovery");
        let safe_name = "在线备份恢复";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let old_path = mods_dir.join("old.jar");
        let new_path = mods_dir.join("new.jar");
        std::fs::write(&old_path, b"old").unwrap();
        std::fs::write(&new_path, b"new").unwrap();
        let new_sha1 = crate::downloader::fs::hash_file_sha1(&new_path).unwrap();
        let transaction_id = begin_online_mod_transaction(&root, safe_name).unwrap();
        let backup_path = prepare_online_mod_replacement(
            &root,
            safe_name,
            &transaction_id,
            &old_path,
            &new_path,
            &new_sha1,
            true,
        )
        .unwrap();
        std::fs::rename(&old_path, &backup_path).unwrap();

        rollback_online_mod_transaction(&root, safe_name, &mods_dir, &transaction_id).unwrap();
        assert_eq!(std::fs::read(&old_path).unwrap(), b"old");
        assert_eq!(std::fs::read(&new_path).unwrap(), b"new");
        assert!(!backup_path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线事务新版已落位可以自动恢复() {
        let root = test_root("online-new-file-recovery");
        let safe_name = "在线新版恢复";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let old_path = mods_dir.join("same.jar");
        let staged_path = mods_dir.join("new.part");
        std::fs::write(&old_path, b"old").unwrap();
        std::fs::write(&staged_path, b"new").unwrap();
        let new_sha1 = crate::downloader::fs::hash_file_sha1(&staged_path).unwrap();
        let transaction_id = begin_online_mod_transaction(&root, safe_name).unwrap();
        let backup_path = prepare_online_mod_replacement(
            &root,
            safe_name,
            &transaction_id,
            &old_path,
            &old_path,
            &new_sha1,
            false,
        )
        .unwrap();
        std::fs::rename(&old_path, &backup_path).unwrap();
        std::fs::rename(&staged_path, &old_path).unwrap();

        assert!(recover_uncommitted_mod_update_transaction(&root, safe_name, &mods_dir).unwrap());
        assert_eq!(std::fs::read(&old_path).unwrap(), b"old");
        assert!(!backup_path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线事务正常提交会清理活动事务和备份() {
        let root = test_root("online-commit");
        let safe_name = "在线事务提交";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let old_path = mods_dir.join("same.jar");
        let staged_path = mods_dir.join("new.part");
        std::fs::write(&old_path, b"old").unwrap();
        std::fs::write(&staged_path, b"new").unwrap();
        let new_sha1 = crate::downloader::fs::hash_file_sha1(&staged_path).unwrap();
        let transaction_id = begin_online_mod_transaction(&root, safe_name).unwrap();
        let backup_path = prepare_online_mod_replacement(
            &root,
            safe_name,
            &transaction_id,
            &old_path,
            &old_path,
            &new_sha1,
            false,
        )
        .unwrap();
        std::fs::rename(&old_path, &backup_path).unwrap();
        std::fs::rename(&staged_path, &old_path).unwrap();

        commit_online_mod_transaction(&root, safe_name, &transaction_id).unwrap();
        let store = load_mod_update_rollback_store(&root, safe_name).unwrap();
        assert!(store.active_transaction.is_none());
        assert!(store.records.is_empty());
        assert!(!backup_path.exists());
        assert_eq!(std::fs::read(&old_path).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn stage_shared_recovery_files(
        root: &std::path::Path,
        name: &str,
        transaction: &str,
        old_files: &[(&str, &[u8])],
        new_file_name: &str,
        new_content: &[u8],
    ) -> Vec<std::path::PathBuf> {
        let mods_dir = crate::instance::version_dir(root, name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let staged = root.join("recovery-seed.part");
        std::fs::write(&staged, new_content).unwrap();
        let new_sha1 = crate::downloader::fs::hash_file_sha1(&staged).unwrap();
        let new_path = mods_dir.join(new_file_name);
        let mut backups = Vec::new();
        for (file_name, content) in old_files {
            let old_path = mods_dir.join(file_name);
            std::fs::write(&old_path, content).unwrap();
            let backup = prepare_online_mod_replacement(
                root,
                name,
                transaction,
                &old_path,
                &new_path,
                &new_sha1,
                false,
            )
            .unwrap();
            std::fs::rename(old_path, &backup).unwrap();
            backups.push(backup);
        }
        std::fs::rename(staged, new_path).unwrap();
        backups
    }

    #[test]
    fn 共享目标恢复遇错即停且修复后能重试与重放日志() {
        let root = test_root("shared-target-retry");
        let name = "共享目标恢复";
        std::fs::create_dir_all(crate::instance::version_dir(&root, name)).unwrap();
        let transaction = begin_online_mod_transaction(&root, name).unwrap();
        let backups = stage_shared_recovery_files(
            &root,
            name,
            &transaction,
            &[
                ("A.jar", b"old-a"),
                ("B.jar", b"old-b"),
                ("C.jar", b"old-c"),
            ],
            "A.jar",
            b"new",
        );
        let mods_dir = crate::instance::version_dir(&root, name).join("mods");
        let main_path = mods_dir.join("main.jar");
        let new_sha1 = crate::downloader::fs::hash_file_sha1(&mods_dir.join("A.jar")).unwrap();
        super::prepare_online_file_creation(&root, name, &transaction, &main_path, &new_sha1)
            .unwrap();
        std::fs::write(&main_path, b"new").unwrap();
        std::fs::write(&backups[1], b"damaged").unwrap();

        let error = recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).unwrap_err();
        assert!(error.contains("B.jar"));
        assert!(!main_path.exists());
        assert!(!mods_dir.join("A.jar").exists());
        assert!(backups[0].exists());
        assert_eq!(std::fs::read(mods_dir.join("C.jar")).unwrap(), b"old-c");
        assert!(!backups[2].exists());
        let pending = load_mod_update_rollback_store(&root, name)
            .unwrap()
            .active_transaction
            .unwrap();
        assert_eq!(pending.entries.len(), 3);
        assert!(pending.created_files.is_empty());
        let journal_path = mod_update_rollback_path(&root, name);
        let pending_journal = std::fs::read(&journal_path).unwrap();

        std::fs::write(&backups[1], b"old-b").unwrap();
        assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).unwrap());
        for (file_name, content) in [
            ("A.jar", b"old-a"),
            ("B.jar", b"old-b"),
            ("C.jar", b"old-c"),
        ] {
            assert_eq!(std::fs::read(mods_dir.join(file_name)).unwrap(), content);
        }
        assert!(backups.iter().all(|path| !path.exists()));

        std::fs::write(&journal_path, pending_journal).unwrap();
        assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).unwrap());
        for (file_name, content) in [
            ("A.jar", b"old-a"),
            ("B.jar", b"old-b"),
            ("C.jar", b"old-c"),
        ] {
            assert_eq!(std::fs::read(mods_dir.join(file_name)).unwrap(), content);
        }
        assert!(!recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 版本九共享目标已部分还原时按旧身份继续恢复() {
        for new_content in [b"new".as_slice(), b"old-a".as_slice()] {
            let root = test_root("legacy-shared-target");
            let name = "旧版部分恢复";
            std::fs::create_dir_all(crate::instance::version_dir(&root, name)).unwrap();
            let transaction = begin_online_mod_transaction(&root, name).unwrap();
            let new_file_name = if cfg!(windows) { "a.jar" } else { "A.jar" };
            let backups = stage_shared_recovery_files(
                &root,
                name,
                &transaction,
                &[("A.jar", b"old-a"), ("B.jar", b"old-b")],
                new_file_name,
                new_content,
            );
            let mods_dir = crate::instance::version_dir(&root, name).join("mods");
            std::fs::remove_file(mods_dir.join(new_file_name)).unwrap();
            std::fs::rename(&backups[0], mods_dir.join("A.jar")).unwrap();
            let journal_path = mod_update_rollback_path(&root, name);
            let mut journal: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
            journal["version"] = serde_json::json!(9);
            journal["activeTransaction"]
                .as_object_mut()
                .unwrap()
                .remove("createdFiles");
            std::fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

            std::fs::write(&backups[1], b"damaged").unwrap();
            assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).is_err());
            assert_eq!(std::fs::read(mods_dir.join("A.jar")).unwrap(), b"old-a");
            std::fs::write(&backups[1], b"old-b").unwrap();
            assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).unwrap());
            assert_eq!(std::fs::read(mods_dir.join("A.jar")).unwrap(), b"old-a");
            assert_eq!(std::fs::read(mods_dir.join("B.jar")).unwrap(), b"old-b");
            assert!(!backups[1].exists());
            assert!(load_mod_update_rollback_store(&root, name)
                .unwrap()
                .active_transaction
                .is_none());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 共享目标恢复拒绝把外部内容或未确认旧文件当作已恢复() {
        for conflict in [
            "changed-content",
            "missing-identity",
            "backup-still-present",
        ] {
            let root = test_root("shared-target-conflict");
            let name = "共享目标保护";
            std::fs::create_dir_all(crate::instance::version_dir(&root, name)).unwrap();
            let transaction = begin_online_mod_transaction(&root, name).unwrap();
            let backups = stage_shared_recovery_files(
                &root,
                name,
                &transaction,
                &[("A.jar", b"old-a"), ("B.jar", b"old-b")],
                "A.jar",
                b"new",
            );
            let mods_dir = crate::instance::version_dir(&root, name).join("mods");
            std::fs::remove_file(mods_dir.join("A.jar")).unwrap();
            if conflict == "backup-still-present" {
                std::fs::copy(&backups[0], mods_dir.join("A.jar")).unwrap();
            } else {
                std::fs::rename(&backups[0], mods_dir.join("A.jar")).unwrap();
            }
            if conflict == "changed-content" {
                std::fs::write(mods_dir.join("A.jar"), b"user-content").unwrap();
            } else if conflict == "missing-identity" {
                with_mod_update_rollback_store(&root, name, |store| {
                    store.active_transaction.as_mut().unwrap().entries[0]
                        .old_sha1
                        .clear();
                    Ok(())
                })
                .unwrap();
            }
            let protected = std::fs::read(mods_dir.join("A.jar")).unwrap();
            assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).is_err());
            assert_eq!(std::fs::read(mods_dir.join("A.jar")).unwrap(), protected);
            assert_eq!(std::fs::read(&backups[1]).unwrap(), b"old-b");
            assert!(!mods_dir.join("B.jar").exists());
            assert!(load_mod_update_rollback_store(&root, name)
                .unwrap()
                .active_transaction
                .is_some());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 多组共享目标重试互不混淆且保留既有新版() {
        let root = test_root("multiple-shared-targets");
        let name = "多组恢复";
        std::fs::create_dir_all(crate::instance::version_dir(&root, name)).unwrap();
        let transaction = begin_online_mod_transaction(&root, name).unwrap();
        let first_backups = stage_shared_recovery_files(
            &root,
            name,
            &transaction,
            &[("A.jar", b"old-a"), ("B.jar", b"old-b")],
            "A.jar",
            b"new-ab",
        );
        let second_backups = stage_shared_recovery_files(
            &root,
            name,
            &transaction,
            &[("C.jar", b"old-c"), ("D.jar", b"old-d")],
            "C.jar",
            b"new-cd",
        );
        let mods_dir = crate::instance::version_dir(&root, name).join("mods");
        let kept_path = mods_dir.join("kept.jar");
        let duplicate_path = mods_dir.join("duplicate.jar");
        std::fs::write(&kept_path, b"keep-existing").unwrap();
        std::fs::write(&duplicate_path, b"old-duplicate").unwrap();
        let kept_sha1 = crate::downloader::fs::hash_file_sha1(&kept_path).unwrap();
        let duplicate_backup = prepare_online_mod_replacement(
            &root,
            name,
            &transaction,
            &duplicate_path,
            &kept_path,
            &kept_sha1,
            true,
        )
        .unwrap();
        std::fs::rename(&duplicate_path, &duplicate_backup).unwrap();
        for (backup, file_name) in [(&first_backups[0], "A.jar"), (&second_backups[0], "C.jar")] {
            std::fs::remove_file(mods_dir.join(file_name)).unwrap();
            std::fs::rename(backup, mods_dir.join(file_name)).unwrap();
        }

        assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods_dir).unwrap());
        for (file_name, content) in [
            ("A.jar", b"old-a".as_slice()),
            ("B.jar", b"old-b"),
            ("C.jar", b"old-c"),
            ("D.jar", b"old-d"),
            ("kept.jar", b"keep-existing"),
            ("duplicate.jar", b"old-duplicate"),
        ] {
            assert_eq!(std::fs::read(mods_dir.join(file_name)).unwrap(), content);
        }
        assert!(load_mod_update_rollback_store(&root, name)
            .unwrap()
            .active_transaction
            .is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 未提交批量事务会在回档读取时逆序恢复() {
        let root = test_root("mod-update-crash-recovery");
        let game_root = root.join(".minecraft");
        let safe_name = "崩溃恢复实例";
        let mods_dir = crate::instance::version_dir(&game_root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let first_backup = mods_dir.join("first.jar.oaoi-old");
        let first_new = mods_dir.join("first-new.jar");
        let second_backup = mods_dir.join("second.jar.oaoi-old");
        let third_old = mods_dir.join("third.jar");
        let manual_backup = mods_dir.join("manual.jar.oaoi-old");
        std::fs::write(&first_backup, b"first-old").unwrap();
        std::fs::write(&first_new, b"first-new").unwrap();
        std::fs::write(&second_backup, b"second-old").unwrap();
        std::fs::write(&third_old, b"third-old").unwrap();
        std::fs::write(&manual_backup, b"manual-old").unwrap();

        let new_sha1 = crate::downloader::fs::hash_file_sha1(&first_new).unwrap();
        let transaction_records = vec![
            ModUpdateTransactionEntry {
                record: ModUpdateRollbackRecord {
                    id: "transaction-first".to_string(),
                    display_name: "First".to_string(),
                    old_file_name: "first.jar".to_string(),
                    old_backup_file_name: "first.jar.oaoi-old".to_string(),
                    old_sha1: None,
                    old_source: None,
                    new_file_name: "first-new.jar".to_string(),
                    new_sha1: new_sha1.clone(),
                    updated_at_ms: 3,
                },
                old_sha1: crate::downloader::fs::hash_file_sha1(&first_backup).unwrap(),
                old_file_identity: None,
                keep_new_on_recovery: false,
                new_file_identity: None,
            },
            ModUpdateTransactionEntry {
                record: ModUpdateRollbackRecord {
                    id: "transaction-second".to_string(),
                    display_name: "Second".to_string(),
                    old_file_name: "second.jar".to_string(),
                    old_backup_file_name: "second.jar.oaoi-old".to_string(),
                    old_sha1: None,
                    old_source: None,
                    new_file_name: "second-new.jar".to_string(),
                    new_sha1: new_sha1.clone(),
                    updated_at_ms: 2,
                },
                old_sha1: crate::downloader::fs::hash_file_sha1(&second_backup).unwrap(),
                old_file_identity: None,
                keep_new_on_recovery: false,
                new_file_identity: None,
            },
            ModUpdateTransactionEntry {
                record: ModUpdateRollbackRecord {
                    id: "transaction-third".to_string(),
                    display_name: "Third".to_string(),
                    old_file_name: "third.jar".to_string(),
                    old_backup_file_name: "third.jar.oaoi-old".to_string(),
                    old_sha1: None,
                    old_source: None,
                    new_file_name: "third-new.jar".to_string(),
                    new_sha1,
                    updated_at_ms: 1,
                },
                old_sha1: crate::downloader::fs::hash_file_sha1(&third_old).unwrap(),
                old_file_identity: None,
                keep_new_on_recovery: false,
                new_file_identity: None,
            },
        ];
        let manual_record = ModUpdateRollbackRecord {
            id: "manual-record".to_string(),
            display_name: "Manual".to_string(),
            old_file_name: "manual.jar".to_string(),
            old_backup_file_name: "manual.jar.oaoi-old".to_string(),
            old_sha1: None,
            old_source: None,
            new_file_name: "manual-new.jar".to_string(),
            new_sha1: String::new(),
            updated_at_ms: 4,
        };
        with_mod_update_rollback_store(&game_root, safe_name, |store| {
            store.records = std::iter::once(manual_record.clone())
                .chain(transaction_records.iter().map(|entry| entry.record.clone()))
                .collect();
            store.active_transaction = Some(ModUpdateTransactionState {
                id: "interrupted-transaction".to_string(),
                started_at_ms: 10,
                entries: transaction_records,
                created_files: Vec::new(),
            });
            Ok(())
        })
        .unwrap();

        let records = list_mod_update_rollbacks_blocking(
            root.to_str().unwrap(), safe_name, &test_instance_token(&game_root, safe_name),
        ).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, manual_record.id);
        assert_eq!(
            std::fs::read(mods_dir.join("first.jar")).unwrap(),
            b"first-old"
        );
        assert_eq!(
            std::fs::read(mods_dir.join("second.jar")).unwrap(),
            b"second-old"
        );
        assert_eq!(std::fs::read(&third_old).unwrap(), b"third-old");
        assert!(!first_new.exists());
        assert!(!mods_dir.join("second-new.jar").exists());
        assert!(!mods_dir.join("third-new.jar").exists());
        assert!(!first_backup.exists());
        assert!(!second_backup.exists());
        assert!(manual_backup.exists());
        let store = load_mod_update_rollback_store(&game_root, safe_name).unwrap();
        assert!(store.active_transaction.is_none());
        assert_eq!(store.records.len(), 1);
        assert_eq!(store.records[0].id, "manual-record");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 批量替换失败会回滚并清理无效记录() {
        let root = test_root("mod-update-persisted-batch-rollback");
        let safe_name = "批量更新实例";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        let temp_dir = root.join("temp");
        std::fs::create_dir_all(&mods_dir).unwrap();
        std::fs::create_dir_all(&temp_dir).unwrap();
        let first_old = mods_dir.join("first.jar");
        let second_old = mods_dir.join("second.jar");
        std::fs::write(&first_old, b"first-old").unwrap();
        std::fs::write(&second_old, b"second-old").unwrap();
        let first = test_pending_update(&mods_dir, &temp_dir, 0, "first.jar", "first-new.jar");
        let second = test_pending_update(&mods_dir, &temp_dir, 1, "second.jar", "second-new.jar");
        std::fs::write(&first.temp_path, b"first-new").unwrap();
        std::fs::write(&second.temp_path, b"second-new").unwrap();
        let cache = ModUpdateCache {
            files: HashMap::from([
                (
                    mod_cache_key("first.jar"),
                    cached_mod_file(&first_old, "first.jar"),
                ),
                (
                    mod_cache_key("second.jar"),
                    cached_mod_file(&second_old, "second.jar"),
                ),
            ]),
            ..ModUpdateCache::default()
        };
        let first_prepared = prepare_staged_mod_update(&cache, &first, None).unwrap();
        let second_prepared = prepare_staged_mod_update(&cache, &second, None).unwrap();
        std::fs::write(&second_old, b"changed-old").unwrap();
        let errors = apply_prepared_mod_updates(
            &root,
            safe_name,
            &mods_dir,
            vec![(&first, first_prepared), (&second, second_prepared)],
            || Ok(()),
        )
        .err()
        .unwrap();

        assert!(errors.iter().any(|error| error.contains("发生变化")));
        assert_eq!(std::fs::read(&first_old).unwrap(), b"first-old");
        assert_eq!(std::fs::read(&second_old).unwrap(), b"changed-old");
        assert!(!mods_dir.join("first-new.jar").exists());
        assert!(!mods_dir.join("second-new.jar").exists());
        assert!(load_mod_update_rollback_store(&root, safe_name)
            .unwrap()
            .records
            .is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 有效备份存在时保留预写回档记录() {
        let root = test_root("mod-update-valid-recovery-record");
        let safe_name = "可恢复实例";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let backup_name = "old.jar.oaoi-old";
        std::fs::write(mods_dir.join(backup_name), b"old").unwrap();
        let record = ModUpdateRollbackRecord {
            id: "recoverable".to_string(),
            display_name: "测试 Mod".to_string(),
            old_file_name: "old.jar".to_string(),
            old_backup_file_name: backup_name.to_string(),
            old_sha1: None,
            old_source: None,
            new_file_name: "new.jar".to_string(),
            new_sha1: String::new(),
            updated_at_ms: 1,
        };
        save_mod_update_rollback_records(&root, safe_name, vec![record]).unwrap();
        let retained = remove_invalid_mod_update_rollback_records(
            &root,
            safe_name,
            &mods_dir,
            &HashSet::from(["recoverable".to_string()]),
        )
        .unwrap();

        assert_eq!(retained, 1);
        assert_eq!(
            load_mod_update_rollback_store(&root, safe_name)
                .unwrap()
                .records
                .len(),
            1
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 系统_dns_成功后不调用_doh() {
        let system_addr: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let doh_called = std::cell::Cell::new(false);
        let addrs = resolve_curseforge_mirror_addrs_with(
            || vec![system_addr],
            || {
                doh_called.set(true);
                Vec::new()
            },
        );

        assert_eq!(addrs, vec![system_addr]);
        assert!(!doh_called.get());
    }

    #[test]
    fn dns_失败缓存时间短于成功缓存() {
        let address: SocketAddr = "127.0.0.1:443".parse().unwrap();
        assert_eq!(
            curseforge_mirror_dns_cache_ttl(&[]),
            CURSEFORGE_MIRROR_DNS_FAILURE_CACHE_TTL
        );
        assert_eq!(
            curseforge_mirror_dns_cache_ttl(&[address]),
            CURSEFORGE_MIRROR_DNS_CACHE_TTL
        );
        assert!(CURSEFORGE_MIRROR_DNS_FAILURE_CACHE_TTL < CURSEFORGE_MIRROR_DNS_CACHE_TTL);
    }

    fn test_instance_token(game_root: &std::path::Path, name: &str) -> String {
        super::instance_directory_token(&crate::instance::version_dir(game_root, name))
            .unwrap()
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn 删除途中遇到占用会报告成功数量并恢复剩余备份() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = test_root("mod-delete-partial");
        let game = root.join(".minecraft");
        let name = "部分删除";
        let mods = crate::instance::version_dir(&game, name).join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        let mut files = Vec::new();
        for file_name in ["first.jar.oaoi-old", "busy.jar.oaoi-old"] {
            let path = mods.join(file_name);
            std::fs::write(&path, file_name.as_bytes()).unwrap();
            files.push(super::OldModBackupSelection { file_name: file_name.into(),
                file_identity: super::regular_file_token(&path).unwrap().unwrap() });
        }
        let busy = std::fs::OpenOptions::new().write(true).share_mode(7).open(mods.join("busy.jar.oaoi-old")).unwrap();
        let result = super::delete_old_mod_backups_blocking(game.to_str().unwrap(), name,
            &test_instance_token(&game, name), files);
        drop(busy);
        assert!(matches!(result, Err(error) if error.contains("已删除 1/2")));
        assert!(!mods.join("first.jar.oaoi-old").exists());
        assert!(mods.join("busy.jar.oaoi-old").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 批量删除要求旧备份列表中的文件身份() {
        let root = test_root("mod-delete-listed-backup");
        let game_root = root.join(".minecraft");
        let name = "旧备份清理";
        let mods = crate::instance::version_dir(&game_root, name).join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        let backup = mods.join("old.jar.oaoi-old");
        std::fs::write(&backup, b"first backup").unwrap();
        let game_dir = game_root.to_string_lossy();
        let identity = test_instance_token(&game_root, name);
        let list = || super::list_old_mod_backups_blocking(&game_dir, name, &identity).unwrap();
        let delete = |items: Vec<super::OldModBackupInfo>| {
            super::delete_old_mod_backups_blocking(&game_dir, name, &identity, items.into_iter()
                .map(|item| super::OldModBackupSelection {
                    file_name: item.file_name,
                    file_identity: item.file_identity,
                })
                .collect())
        };

        let stale = list();
        std::fs::rename(&backup, mods.join("saved.jar.oaoi-old")).unwrap();
        std::fs::write(&backup, b"second backup").unwrap();
        assert!(delete(stale).is_err());
        assert_eq!(std::fs::read(&backup).unwrap(), b"second backup");
        assert_eq!(list().len(), 2);
        assert!(delete(list()).unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 删除状态副本单独保留时仍可重试清理() {
        let root = test_root("retired-state-only");
        let name = "已移出的实例";
        let instance = crate::instance::version_dir(&root, name);
        std::fs::create_dir_all(&instance).unwrap();
        let sidecar = super::staged_instance_mod_state_path(&root, name);
        let state = super::InstanceDeletionModState {
            format: super::INSTANCE_DELETE_STATE_FORMAT.to_string(),
            identity: super::instance_directory_identity(&instance).unwrap(),
            instance_name: Some(name.to_string()),
            rollback_data: serde_json::to_vec(&super::empty_mod_update_rollback_store()).unwrap(),
        };
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&sidecar, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(super::list_retired_instances_in(&root).unwrap().is_empty());

        std::fs::rename(&instance, root.join("moved-out")).unwrap();
        std::fs::create_dir(&instance).unwrap();
        let items = super::list_retired_instances_in(&root).unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].id.starts_with("mod-state:"));
        super::retry_retired_instance_cleanup_in(&root, &items[0].id, Some(name)).unwrap();
        assert!(super::list_retired_instances_in(&root).unwrap().is_empty());
        assert!(instance.is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 记录创建意图后保留同摘要的其他文件() {
        let root = test_root("online-create-identical-file");
        let name = "创建意图测试";
        let mods = crate::instance::version_dir(&root, name).join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        let staged = root.join("staged.part");
        let target = mods.join("new.jar");
        std::fs::write(&staged, b"matching bytes").unwrap();
        let sha1 = crate::downloader::fs::hash_file_sha1(&staged).unwrap();
        let transaction = begin_online_mod_transaction(&root, name).unwrap();
        super::prepare_online_file_creation_from_staging(
            &root, name, &transaction, &target, &staged, &sha1,
        ).unwrap();
        std::fs::copy(&staged, &target).unwrap();

        assert!(recover_uncommitted_mod_update_transaction(&root, name, &mods).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"matching bytes");
        assert!(load_mod_update_rollback_store(&root, name).unwrap().active_transaction.is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 回档记录并发写入不会丢失或产生半截_json() {
        let root = test_root("mod-update-store");
        let safe_name = "并发实例";
        std::fs::create_dir_all(crate::instance::version_dir(&root, safe_name)).unwrap();
        let mut workers = Vec::new();
        for index in 0..16u64 {
            let root = root.clone();
            workers.push(std::thread::spawn(move || {
                save_mod_update_rollback_record(
                    &root,
                    safe_name,
                    ModUpdateRollbackRecord {
                        id: format!("record-{}", index),
                        display_name: format!("Mod {}", index),
                        old_file_name: format!("old-{}.jar", index),
                        old_backup_file_name: format!("old-{}.jar.oaoi-old", index),
                        old_sha1: None,
                        old_source: None,
                        new_file_name: format!("new-{}.jar", index),
                        new_sha1: format!("sha1-{}", index),
                        updated_at_ms: index,
                    },
                )
                .unwrap();
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }

        let store = load_mod_update_rollback_store(&root, safe_name).unwrap();
        assert_eq!(store.records.len(), 16);
        let path = mod_update_rollback_path(&root, safe_name);
        let data = std::fs::read_to_string(&path).unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&data).is_ok());
        let parent = path.parent().unwrap();
        assert!(std::fs::read_dir(parent).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 损坏回档_json_不会被空数据覆盖() {
        let root = test_root("mod-update-corrupt-store");
        let safe_name = "损坏回档实例";
        let path = mod_update_rollback_path(&root, safe_name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = b"{ damaged rollback json";
        std::fs::write(&path, original).unwrap();

        let error = load_mod_update_rollback_store(&root, safe_name)
            .err()
            .unwrap();
        assert!(error.contains("原文件已保留"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 中断删除后恢复未删备份和对应回档记录() {
        let root = test_root("mod-backup-delete-recovery");
        let game_root = root.join(".minecraft");
        let name = "回档实例";
        let mods = crate::instance::version_dir(&game_root, name).join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        let mut entries = Vec::new();
        let mut records = Vec::new();
        for (index, file_name) in ["keep.jar.oaoi-old", "removed.jar.oaoi-old"]
            .into_iter()
            .enumerate()
        {
            let staged_name = format!(".oaoi-delete-{index:032x}");
            let staged = mods.join(&staged_name);
            std::fs::write(&staged, b"backup").unwrap();
            let sha1 = crate::downloader::fs::hash_file_sha1(&staged).unwrap();
            entries.push(super::StagedModBackupDeletion {
                file_name: file_name.into(),
                staged_name,
                sha1,
                file_identity: if index == 0 { super::regular_file_token(&staged).unwrap() } else { None },
            });
            records.push(ModUpdateRollbackRecord {
                id: index.to_string(),
                display_name: file_name.into(),
                old_file_name: format!("old-{index}.jar"),
                old_backup_file_name: file_name.into(),
                old_sha1: None,
                old_source: None,
                new_file_name: format!("new-{index}.jar"),
                new_sha1: String::new(),
                updated_at_ms: index as u64,
            });
            if index == 1 {
                std::fs::remove_file(staged).unwrap();
            }
        }
        super::with_mod_update_rollback_store(&game_root, name, |store| {
            store.active_backup_deletion = Some(entries);
            store.records = records;
            Ok(())
        })
        .unwrap();
        let backups = super::list_old_mod_backups_blocking(
            &root.to_string_lossy(), name, &test_instance_token(&game_root, name),
        ).unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].file_name, "keep.jar.oaoi-old");
        assert_eq!(
            std::fs::read(mods.join("keep.jar.oaoi-old")).unwrap(),
            b"backup"
        );
        let store = load_mod_update_rollback_store(&game_root, name).unwrap();
        assert!(store.active_backup_deletion.is_none());
        assert_eq!(store.records.len(), 1);
        assert_eq!(store.records[0].old_backup_file_name, "keep.jar.oaoi-old");
        assert_eq!(
            root.canonicalize().unwrap().parent().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 更新接口响应体超过上限会被拒绝() {
        let mut oversized = Cursor::new(b"12345".to_vec());
        assert!(read_response_body_with_limit(&mut oversized, None, 4).is_err());

        let mut exact = Cursor::new(b"1234".to_vec());
        assert_eq!(
            read_response_body_with_limit(&mut exact, Some(4), 4).unwrap(),
            b"1234"
        );
    }

    #[test]
    fn 更新缓存同大小同时间也必须匹配内容身份() {
        let cached = CachedModFile {
            size: 4,
            modified_ms: 100,
            sha1: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            ..CachedModFile::default()
        };
        assert!(cached_file_identity_matches(
            &cached,
            4,
            100,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        assert!(!cached_file_identity_matches(
            &cached,
            4,
            100,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        ));
    }

    #[test]
    fn 已安装项目_id_缓存必须对应当前文件内容() {
        let root = test_root("mod-project-identity-cache");
        let safe_name = "项目身份实例";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let mod_path = mods_dir.join("identity.jar");
        std::fs::write(&mod_path, b"aaaa").unwrap();
        let sha1 = crate::downloader::fs::hash_file_sha1(&mod_path).unwrap();

        let cached_file = CachedModFile {
            file_name: "identity.jar".to_string(),
            rel: "mods/identity.jar".to_string(),
            size: 4,
            sha1: Some(sha1),
            modrinth_project_id: Some("modrinth-project".to_string()),
            modrinth_version_id: Some("modrinth-version".to_string()),
            curseforge_project_id: Some(123),
            curseforge_file_id: Some(456),
            ..CachedModFile::default()
        };
        let mut cache = ModUpdateCache {
            version: UPDATE_CACHE_VERSION,
            name: safe_name.to_string(),
            mc_version: "1.21.1".to_string(),
            loader: "fabric".to_string(),
            files: std::collections::HashMap::from([("identity.jar".to_string(), cached_file)]),
            ..ModUpdateCache::default()
        };
        save_update_cache(&root, safe_name, &cache).unwrap();

        let active_files = HashSet::from(["mods/identity.jar".to_string()]);
        assert!(
            load_cached_installed_projects_by_file(&root, safe_name, &HashSet::new()).is_empty()
        );
        assert!(load_cached_installed_projects_by_file(&root, safe_name, &active_files).is_empty());
        for (source, project_id, expected) in [
            ("modrinth", "modrinth-project", "mr:modrinth-project"),
            ("curseforge", "123", "cf:123"),
        ] {
            let cached_file = cache.files.get_mut("identity.jar").unwrap();
            cached_file.installed_project = Some(super::InstalledModProject {
                source: source.to_string(),
                project_id: project_id.to_string(),
            });
            save_update_cache(&root, safe_name, &cache).unwrap();
            let projects = load_cached_installed_projects_by_file(&root, safe_name, &active_files);
            assert_eq!(projects["mods/identity.jar"], expected);
        }

        let mut formerly_disabled = cache.files.remove("identity.jar").unwrap();
        formerly_disabled.file_name = "identity.jar.disabled".to_string();
        formerly_disabled.rel = "mods/identity.jar.disabled".to_string();
        cache
            .files
            .insert(formerly_disabled.file_name.clone(), formerly_disabled);
        save_update_cache(&root, safe_name, &cache).unwrap();
        assert_eq!(
            load_cached_installed_projects_by_file(&root, safe_name, &active_files)
                ["mods/identity.jar"],
            "cf:123",
        );
        let disabled_path = mods_dir.join("identity.jar.DISABLED");
        std::fs::write(&disabled_path, b"aaaa").unwrap();
        assert!(load_cached_installed_projects_by_file(&root, safe_name, &active_files).is_empty());
        std::fs::remove_file(disabled_path).unwrap();
        std::fs::write(&mod_path, b"bbbb").unwrap();
        assert!(load_cached_installed_projects_by_file(&root, safe_name, &active_files).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}
