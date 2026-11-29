use crate::downloader::manager::same_destination;
use crate::downloader::{
    DownloadCandidate, DownloadEngineOptions, DownloadManager, DownloadRequest,
};
use crate::instance::{cf_api_key, resolve_game_dir, safe_path_name, version_dir};
use crate::modpack::MAX_MODPACK_ENTRY_SIZE;
use crate::modpack_sources::{
    curseforge_content_class_id, curseforge_source_relative_path, CurseForgeFileSource,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
static MOD_DOWNLOAD_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static ONLINE_MOD_STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_DEPENDENCY_DEPTH: usize = 8;
const ONLINE_MOD_BACKUP_SUFFIX: &str = ".oaoi-online-old";

#[derive(Clone, Default)]
struct ExpectedDownloadFile {
    size: Option<u64>,
    sha1: Option<String>,
}

struct OnlineModCancelGuard {
    name: String,
}

impl OnlineModCancelGuard {
    fn register(name: &str, progress_id: Option<&str>, game_dir: Option<&str>) -> Result<Self, String> {
        crate::instance::try_register_cancel_for_progress(name, progress_id, game_dir)?;
        Ok(Self {
            name: name.to_string(),
        })
    }
}

impl Drop for OnlineModCancelGuard {
    fn drop(&mut self) {
        crate::instance::unregister_cancel(&self.name);
    }
}

#[derive(Default)]
struct ModDownloadTransaction {
    created_files: Vec<PathBuf>,
    published_file_identities: HashMap<PathBuf, crate::mod_update::InstanceDirectoryIdentity>,
    temporary_files: Vec<PathBuf>,
    replaced_files: Vec<(PathBuf, PathBuf)>,
    persistent_context: Option<(PathBuf, String, PathBuf)>,
    instance_identity: Option<crate::mod_update::InstanceDirectoryIdentity>,
    persistent_transaction_id: Option<String>,
    selected_versions: Vec<SelectedModVersion>,
    expected_content_files: Vec<(PathBuf, String)>,
    installed_mod_sources: Vec<crate::mod_update::InstalledModSource>,
    curseforge_sources: Vec<(PathBuf, CurseForgeFileSource)>,
    warnings: Vec<String>,
    finished: bool,
}

struct SelectedModVersion {
    version_key: String,
    project_key: Option<String>,
    mod_ids: HashSet<String>,
    path: PathBuf,
}

impl SelectedModVersion {
    fn new(source: &str, project_id: &str, version_id: &str, path: &Path) -> Self {
        Self {
            version_key: format!("{}:{}", source, version_id),
            project_key: (!project_id.trim().is_empty())
                .then(|| format!("{}:{}", source, project_id.trim())),
            mod_ids: HashSet::new(),
            path: path.to_path_buf(),
        }
    }
}

impl ModDownloadTransaction {
    fn for_instance(game_root: &Path, safe_name: &str, mods_dir: &Path) -> Self {
        Self {
            created_files: Vec::new(),
            published_file_identities: HashMap::new(),
            temporary_files: Vec::new(),
            replaced_files: Vec::new(),
            persistent_context: Some((
                game_root.to_path_buf(),
                safe_name.to_string(),
                mods_dir.to_path_buf(),
            )),
            instance_identity: None,
            persistent_transaction_id: None,
            selected_versions: Vec::new(),
            expected_content_files: Vec::new(),
            installed_mod_sources: Vec::new(),
            curseforge_sources: Vec::new(),
            warnings: Vec::new(),
            finished: false,
        }
    }

    fn ensure_bound_instance(&self) -> Result<(), String> {
        let (Some((game_root, safe_name, _)), Some(expected)) =
            (&self.persistent_context, &self.instance_identity)
        else {
            return Ok(());
        };
        if crate::mod_update::instance_directory_identity(&version_dir(game_root, safe_name))?
            .as_ref()
            != Some(expected)
        {
            return Err("在线下载的目标实例目录已变化".to_string());
        }
        Ok(())
    }

    fn ensure_content_dir(&self, path: &Path) -> Result<(), String> {
        self.ensure_bound_instance()?;
        crate::downloader::fs::ensure_managed_path_safe(path)?;
        if self.instance_identity.is_none() {
            return std::fs::create_dir_all(path).map_err(|error| error.to_string());
        }
        // 只创建资源子目录。实例被移出时，下载不能重新创建整个父目录。
        match std::fs::create_dir(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(error) => return Err(format!("创建实例内容目录失败: {error}")),
        }
        self.ensure_bound_instance()
    }

    fn check_selected_version(&self, candidate: &SelectedModVersion) -> Result<(), String> {
        for selected in &self.selected_versions {
            let same_project =
                candidate.project_key.is_some() && candidate.project_key == selected.project_key;
            if selected.version_key != candidate.version_key
                && (same_project
                    || same_destination(&selected.path, &candidate.path)
                    || mod_id_sets_overlap(&selected.mod_ids, &candidate.mod_ids))
            {
                return Err(format!(
                    "精确版本依赖冲突：{} 已选 {}，不能同时选择 {}",
                    candidate.project_key.as_deref().unwrap_or_else(|| {
                        candidate
                            .path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("未知 Mod")
                    }),
                    selected.version_key,
                    candidate.version_key
                ));
            }
        }
        Ok(())
    }

    fn has_selected_project(&self, source: &str, project_id: &str) -> bool {
        let project_key = format!("{}:{}", source, project_id.trim());
        !project_id.trim().is_empty()
            && self
                .selected_versions
                .iter()
                .any(|selected| selected.project_key.as_deref() == Some(project_key.as_str()))
    }

    fn record_selected_version(&mut self, candidate: SelectedModVersion) {
        self.selected_versions.push(candidate);
    }

    fn record(&mut self, path: PathBuf) {
        self.created_files.push(path);
    }

    fn record_replacement(&mut self, original: PathBuf, backup: PathBuf) {
        self.replaced_files.push((original, backup));
    }

    fn was_created(&self, path: &Path) -> bool {
        self.created_files
            .iter()
            .any(|created| same_destination(created, path))
    }

    fn forget_expected_content(&mut self, path: &Path) {
        self.expected_content_files
            .retain(|(expected, _)| !same_destination(expected, path));
        self.installed_mod_sources
            .retain(|source| !same_destination(&source.path, path));
        self.curseforge_sources
            .retain(|(stored, _)| !same_destination(stored, path));
    }

    fn expect_content_file(&mut self, path: &Path, sha1: &str) {
        self.forget_expected_content(path);
        self.expected_content_files
            .push((path.to_path_buf(), sha1.to_string()));
    }

    fn discard_created_dependency(&mut self, path: &Path) -> Result<(), String> {
        self.ensure_bound_instance()?;
        let identity = self.published_file_identities.get(path)
            .ok_or("无法确认临时前置文件属于本次下载")?;
        crate::mod_update::remove_owned_regular_file(path, identity)?;
        self.forget_expected_content(path);
        self.published_file_identities.remove(path);
        self.created_files.retain(|created| !same_destination(created, path));
        Ok(())
    }

    fn record_installed_mod_source(
        &mut self,
        path: &Path,
        source: &str,
        project_id: &str,
        version_id: &str,
        downloads: &[String],
        expected_file: &ExpectedDownloadFile,
        cancel_name: Option<&str>,
    ) -> Result<(), String> {
        let source = match source {
            "mr" if !project_id.is_empty() && !version_id.is_empty() => "modrinth",
            "cf" if project_id.parse::<u32>().is_ok_and(|id| id > 0)
                && version_id.parse::<u32>().is_ok_and(|id| id > 0) =>
            {
                "curseforge"
            }
            _ => return Ok(()),
        };
        crate::downloader::fs::ensure_managed_path_safe(path)?;
        let hash = match self
            .expected_content_files
            .iter()
            .find(|(file, _)| same_destination(file, path))
        {
            Some((_, hash)) => hash.clone(),
            None => hash_online_file(path, cancel_name)?,
        };
        if expected_file
            .sha1
            .as_deref()
            .is_some_and(|expected| !hash.eq_ignore_ascii_case(expected))
        {
            return Err(format!("Mod 内容与所选平台版本不一致: {}", path.display()));
        }
        self.expect_content_file(path, &hash);
        self.installed_mod_sources
            .push(crate::mod_update::InstalledModSource {
                path: path.to_path_buf(),
                sha1: hash,
                source,
                project_id: project_id.to_string(),
                version_id: version_id.to_string(),
                downloads: if expected_file.sha1.is_some() {
                    downloads.to_vec()
                } else {
                    Vec::new()
                },
            });
        Ok(())
    }

    fn cache_installed_mod_sources(&mut self, loader: &str, mc_version: &str) {
        let Some((game_root, safe_name, _)) = self.persistent_context.as_ref() else {
            return;
        };
        if let Err(error) = crate::mod_update::cache_installed_mod_sources(
            game_root,
            safe_name,
            loader,
            mc_version,
            &self.installed_mod_sources,
        ) {
            self.warnings.push(format!("Mod 平台来源保存失败: {error}"));
        }
    }

    fn record_curseforge_file_source(
        &mut self,
        path: PathBuf,
        file: &serde_json::Value,
        project_id: u64,
        class_id: Option<u64>,
    ) {
        let Some(source) = u32::try_from(project_id).ok().and_then(|project_id| {
            let file_id = u32::try_from(file["id"].as_u64()?).ok()?;
            CurseForgeFileSource::from_platform_file(file, project_id, file_id, class_id)
        }) else {
            return;
        };
        self.curseforge_sources
            .retain(|(previous, _)| !same_destination(previous, &path));
        self.curseforge_sources.push((path, source));
    }

    fn verified_curseforge_sources(
        &self,
        instance_dir: &Path,
        cancel_name: Option<&str>,
        opened: &mut Vec<std::fs::File>,
    ) -> Result<Vec<(String, CurseForgeFileSource)>, String> {
        let mut sources = Vec::new();
        for (path, source) in &self.curseforge_sources {
            ensure_optional_cancel_not_requested(cancel_name)?;
            let relative = curseforge_source_relative_path(instance_dir, path)
                .ok_or("CurseForge 来源文件不属于当前实例")?;
            if !self.expected_content_files.iter().any(|(expected, sha1)| {
                same_destination(expected, path) && sha1.eq_ignore_ascii_case(&source.sha1)
            }) {
                opened.push(self.open_verified_content(path, &source.sha1, cancel_name)?);
            }
            sources.push((relative, source.clone()));
        }
        Ok(sources)
    }

    fn ensure_persistent_transaction(&mut self) -> Result<Option<String>, String> {
        self.ensure_bound_instance()?;
        let Some((game_root, safe_name, _)) = self.persistent_context.as_ref() else {
            return Ok(None);
        };
        if let Some(transaction_id) = self.persistent_transaction_id.as_ref() {
            return Ok(Some(transaction_id.clone()));
        }
        let transaction_id = crate::mod_update::begin_online_mod_transaction_on_instance(
            game_root,
            safe_name,
            self.instance_identity.as_ref(),
        )?;
        self.persistent_transaction_id = Some(transaction_id.clone());
        Ok(Some(transaction_id))
    }

    fn prepare_creation(
        &mut self,
        path: &Path,
        staged_path: &Path,
        sha1: &str,
    ) -> Result<Option<crate::mod_update::InstanceDirectoryIdentity>, String> {
        let Some(transaction_id) = self.ensure_persistent_transaction()? else {
            return Ok(None);
        };
        let (game_root, safe_name, _) = self.persistent_context.as_ref().unwrap();
        crate::mod_update::prepare_online_file_creation_from_staging(
            game_root,
            safe_name,
            &transaction_id,
            path,
            staged_path,
            sha1,
        ).map(Some)
    }

    fn prepare_replacement(
        &mut self,
        original: &Path,
        new_path: &Path,
        new_sha1: &str,
        snapshot: &crate::mod_update::ModFileSnapshot,
    ) -> Result<PathBuf, String> {
        let Some((game_root, safe_name, _)) = self.persistent_context.clone() else {
            return next_online_backup_path(original);
        };
        let transaction_id = self.ensure_persistent_transaction()?.unwrap();
        crate::mod_update::prepare_online_mod_replacement_from_snapshot(
            &game_root,
            &safe_name,
            &transaction_id,
            original,
            new_path,
            new_sha1,
            // 新目标始终由带有文件身份的创建日志撤销；替换日志只还原备份。
            true,
            snapshot,
        )
    }

    fn validate_dependencies(
        &self, loader: &str, mc_version: &str, java: &crate::mod_analyzer::ModJavaRuntime,
    ) -> Result<Vec<std::fs::File>, String> {
        let Some((game_root, safe_name, _)) = self.persistent_context.as_ref() else {
            return Ok(Vec::new());
        };
        crate::mod_analyzer::validate_mod_download_dependencies(
            game_root,
            safe_name,
            loader,
            mc_version,
            &self.created_files,
            &self.replaced_files,
            java,
        )
        .map_err(|error| format!("安装后的前置依赖不满足: {}", error))
    }

    #[cfg(test)]
    fn commit(&mut self) -> Result<(), String> {
        self.commit_with_cancel(None)
    }

    #[cfg(test)]
    fn commit_with_cancel(&mut self, cancel_name: Option<&str>) -> Result<(), String> {
        self.commit_with_progress(cancel_name, || {})
    }

    fn open_verified_content(
        &self,
        path: &Path,
        expected_sha1: &str,
        cancel_name: Option<&str>,
    ) -> Result<std::fs::File, String> {
        ensure_optional_cancel_not_requested(cancel_name)?;
        let commit_error = |error| format!("提交前无法核验 {}: {error}", path.display());
        let mut file = crate::downloader::fs::open_stable_read(path).map_err(commit_error)?;
        let cancel = cancel_name.and_then(crate::instance::install_cancel_flag);
        let snapshot = crate::mod_update::mod_file_snapshot(path, &mut file, cancel.as_deref());
        ensure_optional_cancel_not_requested(cancel_name)?;
        let snapshot = snapshot.map_err(commit_error)?;
        if self.published_file_identities.get(path).is_some_and(|expected| snapshot.identity != *expected) {
            return Err(format!("提交前文件已被替换: {}", path.display()));
        }
        if !snapshot.sha1.eq_ignore_ascii_case(expected_sha1) {
            return Err(format!("提交前文件内容已变化: {}", path.display()));
        }
        ensure_optional_cancel_not_requested(cancel_name)?;
        Ok(file)
    }

    fn commit_with_progress(
        &mut self,
        cancel_name: Option<&str>,
        on_commit: impl FnOnce(),
    ) -> Result<(), String> {
        self.ensure_bound_instance()?;
        // 同一批文件从校验到来源提交一直持有已核验句柄。
        let mut opened = Vec::with_capacity(self.expected_content_files.len());
        for (path, expected_sha1) in &self.expected_content_files {
            opened.push(self.open_verified_content(path, expected_sha1, cancel_name)?);
        }
        let sources = if let Some((game_root, safe_name, _)) = self.persistent_context.as_ref() {
            self.verified_curseforge_sources(&version_dir(game_root, safe_name), cancel_name, &mut opened)?
        } else {
            Vec::new()
        };
        // 与取消共用状态锁，确定从何时起事务必须完成提交或报告实际写盘失败。
        if let Some(cancel_name) = cancel_name.filter(|name| !name.is_empty()) {
            if let Err(error) = crate::instance::begin_install_commit(cancel_name) {
                ensure_not_cancelled(cancel_name)?;
                return Err(error);
            }
        }
        self.ensure_bound_instance()?;
        on_commit();
        if let Some((game_root, safe_name, _)) = self.persistent_context.as_ref() {
            if let Err(error) = crate::mod_update::save_verified_curseforge_sources_on_instance(
                game_root,
                safe_name,
                sources,
                self.instance_identity.as_ref(),
            ) {
                // 来源缓存失败不撤销已核验安装。
                eprintln!("[mod-download] 保存 CurseForge 文件来源失败: {error}");
                self.warnings.push(format!("CurseForge 来源缓存保存失败: {error}"));
            }
        }
        self.ensure_bound_instance()?;
        let persisted = self.persistent_transaction_id.is_some();
        if let (Some((game_root, safe_name, _)), Some(transaction_id)) = (
            self.persistent_context.as_ref(),
            self.persistent_transaction_id.as_deref(),
        ) {
            self.warnings.extend(crate::mod_update::commit_online_mod_transaction(
                game_root,
                safe_name,
                transaction_id,
            )?);
        }
        drop(opened);
        self.finished = true;
        self.created_files.clear();
        self.temporary_files.clear();
        self.expected_content_files.clear();
        if persisted {
            self.replaced_files.clear();
        } else {
            for (_, backup) in self.replaced_files.drain(..) {
                if let Err(error) = std::fs::remove_file(&backup) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        eprintln!(
                            "[mod-download] 清理旧版备份失败 {}: {}",
                            backup.display(),
                            error
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if !self.temporary_files.is_empty() || self.persistent_transaction_id.is_some() {
            self.ensure_bound_instance()?;
        }
        let mut errors = Vec::new();
        // 已发布文件交给持久事务按内容身份恢复，只有私有下载临时文件按内存清理。
        let cleanup_files = self.temporary_files.iter().chain(
            self.created_files
                .iter()
                .filter(|_| self.persistent_transaction_id.is_none()),
        );
        for path in cleanup_files {
            if let Err(error) = std::fs::remove_file(path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    errors.push(format!(
                        "移除本次下载文件失败 {}: {}",
                        path.display(),
                        error
                    ));
                }
            }
        }
        if let (Some((game_root, safe_name, mods_dir)), Some(transaction_id)) = (
            self.persistent_context.as_ref(),
            self.persistent_transaction_id.as_deref(),
        ) {
            if let Err(error) = crate::mod_update::rollback_online_mod_transaction(
                game_root,
                safe_name,
                mods_dir,
                transaction_id,
            ) {
                errors.push(error);
            }
        } else {
            for (original, backup) in self.replaced_files.iter().rev() {
                if let Err(error) = crate::mod_update::move_content_to_vacant_path(backup, original) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        errors.push(format!("恢复旧版失败 {}: {}", original.display(), error));
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl Drop for ModDownloadTransaction {
    fn drop(&mut self) {
        if let Err(error) = self.rollback() {
            eprintln!("[mod-download] 自动回滚失败: {}", error);
        }
    }
}

#[derive(Default)]
struct InstalledDependencyIndex {
    #[cfg(test)]
    mod_ids: HashSet<String>,
    project_ids: HashSet<String>,
    active_files: HashSet<String>,
    file_projects: HashMap<String, String>,
    cache_checked_files: HashSet<String>,
    metadata: crate::mod_analyzer::InstalledModMetadata,
}

impl InstalledDependencyIndex {
    #[cfg(test)]
    fn load(game_root: &Path, safe_name: &str, mods_dir: &Path, loader: &str) -> Self {
        Self::load_for_game(game_root, safe_name, mods_dir, loader, "").unwrap()
    }

    fn load_for_game(
        game_root: &Path,
        safe_name: &str,
        mods_dir: &Path,
        loader: &str,
        mc_version: &str,
    ) -> Result<Self, String> {
        let mut index = Self {
            metadata: crate::mod_analyzer::InstalledModMetadata::load_for_game(
                mods_dir, loader, mc_version,
            )?,
            ..Self::default()
        };
        index.rebuild_active_ids(game_root, safe_name, loader);
        Ok(index)
    }

    #[cfg(test)]
    fn record_mod_id(&mut self, mod_id: &str) {
        self.mod_ids.extend(dependency_identity_keys(mod_id));
    }

    fn refresh(
        &mut self,
        game_root: &Path,
        safe_name: &str,
        mods_dir: &Path,
        loader: &str,
        changed_file: Option<&str>,
    ) -> Result<(), String> {
        let changed_files = self.metadata.refresh(mods_dir, loader, changed_file)?;
        for file in changed_files {
            self.file_projects.remove(&file);
            self.cache_checked_files.remove(&file);
        }
        self.rebuild_active_ids(game_root, safe_name, loader);
        Ok(())
    }

    fn rebuild_active_ids(&mut self, game_root: &Path, safe_name: &str, loader: &str) {
        #[cfg(test)]
        {
            let (mod_ids, _) = self.metadata.active_ids(loader);
            self.mod_ids.clear();
            for mod_id in mod_ids {
                self.record_mod_id(&mod_id);
            }
        }
        self.active_files = self.metadata.active_files(loader);
        let unchecked_files = self
            .active_files
            .difference(&self.cache_checked_files)
            .cloned()
            .collect::<HashSet<_>>();
        if !unchecked_files.is_empty() {
            for (file, project) in crate::mod_update::load_cached_installed_projects_by_file(
                game_root,
                safe_name,
                &unchecked_files,
            ) {
                self.file_projects.entry(file).or_insert(project);
            }
            self.cache_checked_files.extend(unchecked_files);
        }
        self.project_ids.clear();
        for (file, project) in &self.file_projects {
            if self.active_files.contains(file) {
                self.project_ids.insert(project.clone());
            }
        }
    }

    fn record_file_project(&mut self, source: &str, project_id: &str, file_name: &str) {
        let project_id = project_id.trim();
        if project_id.is_empty() {
            return;
        }
        let file = format!("mods/{}", file_name);
        let identity = format!("{}:{}", source, project_id);
        let previous = self.file_projects.insert(file.clone(), identity.clone());
        if self.active_files.contains(&file) {
            if let Some(previous) = previous.filter(|previous| previous != &identity) {
                // 两个活动文件可指向同一项目；只有最后一个离开时才移除项目索引。
                if !self
                    .file_projects
                    .iter()
                    .any(|(file, project)| project == &previous && self.active_files.contains(file))
                {
                    self.project_ids.remove(&previous);
                }
            }
            self.project_ids.insert(identity);
        }
    }

    #[cfg(test)]
    fn record_project(&mut self, source: &str, project_id: &str) {
        let project_id = project_id.trim();
        if !project_id.is_empty() {
            self.project_ids
                .insert(format!("{}:{}", source, project_id));
        }
    }

    fn has_project(&self, source: &str, project_id: &str) -> bool {
        self.project_ids
            .contains(&format!("{}:{}", source, project_id.trim()))
    }

    #[cfg(test)]
    fn has_mod_aliases(&self, aliases: &[String]) -> bool {
        aliases.iter().any(|alias| {
            dependency_identity_keys(alias)
                .iter()
                .any(|key| self.mod_ids.contains(key))
        })
    }

    fn retain_dependency_candidate(
        &mut self,
        game_root: &Path,
        safe_name: &str,
        mods_dir: &Path,
        loader: &str,
        file_name: &str,
        discard_duplicate: bool,
        transaction: &mut ModDownloadTransaction,
    ) -> Result<bool, String> {
        let previous_id_sets = discard_duplicate.then(|| self.metadata.active_primary_id_sets(loader));
        self.refresh(game_root, safe_name, mods_dir, loader, Some(file_name))?;
        if let Some(previous_id_sets) = previous_id_sets {
            let candidate_ids = self.metadata.active_primary_ids(file_name, loader);
            if !candidate_ids.is_empty()
                && previous_id_sets.values().any(|installed| candidate_ids.is_subset(installed))
            {
                // 只有旧归档完整提供该候选的顶层身份，才可丢弃本次下载并沿用旧版前置。
                transaction.discard_created_dependency(&mods_dir.join(file_name))?;
                self.refresh(game_root, safe_name, mods_dir, loader, None)?;
                eprintln!("[dep] 已安装同 Mod ID 前置，丢弃重复文件: {}", file_name);
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn dependency_identity_keys(value: &str) -> Vec<String> {
    let normalized = value
        .trim()
        .chars()
        .flat_map(char::to_lowercase)
        .collect::<String>();
    if normalized.is_empty() {
        return Vec::new();
    }
    vec![normalized]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DependencyProjectType {
    Mod,
    ResourcePack,
    Shader,
}

impl DependencyProjectType {
    fn from_modrinth(project: &serde_json::Value) -> Result<Self, String> {
        match project["project_type"].as_str() {
            Some("mod") => Ok(Self::Mod),
            Some("resourcepack") => Ok(Self::ResourcePack),
            Some("shader") => Ok(Self::Shader),
            _ => Err("Modrinth 前置项目类型缺失或不受支持".to_string()),
        }
    }

    fn from_curseforge(project: &serde_json::Value) -> Result<Self, String> {
        match project["classId"].as_u64() {
            Some(6) => Ok(Self::Mod),
            Some(12) => Ok(Self::ResourcePack),
            Some(6552) => Ok(Self::Shader),
            _ => Err("CurseForge 前置项目类型缺失或不受支持".to_string()),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::ResourcePack => "resourcepack",
            Self::Shader => "shader",
        }
    }

    fn sub_dir(self) -> &'static str {
        match self {
            Self::Mod => "mods",
            Self::ResourcePack => "resourcepacks",
            Self::Shader => "shaderpacks",
        }
    }
}

fn fetch_dependency_json(
    http: &reqwest::blocking::Client,
    url: &str,
    curseforge: bool,
    cancel_name: &str,
) -> Result<serde_json::Value, String> {
    ensure_not_cancelled(cancel_name)?;
    let mut request = http.get(url).timeout(std::time::Duration::from_secs(15));
    if curseforge {
        request = request.header("x-api-key", &cf_api_key());
    }
    let response = request.send().map_err(|e| format!("前置请求失败: {}", e))?;
    ensure_not_cancelled(cancel_name)?;
    if !response.status().is_success() {
        return Err(format!("前置请求失败: HTTP {}", response.status()));
    }
    let value = response
        .json()
        .map_err(|e| format!("解析前置失败: {}", e))?;
    ensure_not_cancelled(cancel_name)?;
    Ok(value)
}

fn modrinth_expected_file(file: &serde_json::Value) -> ExpectedDownloadFile {
    ExpectedDownloadFile {
        size: file["size"].as_u64().filter(|size| *size > 0),
        sha1: file["hashes"]["sha1"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    }
}

fn curseforge_expected_file(file: &serde_json::Value) -> ExpectedDownloadFile {
    ExpectedDownloadFile {
        size: file["fileLength"].as_u64().filter(|size| *size > 0),
        sha1: crate::modpack_sources::sha1_from_curseforge_hashes(&file["hashes"]),
    }
}

fn validate_existing_download(
    path: &std::path::Path,
    file_name: &str,
    expected: &ExpectedDownloadFile,
    cancel_name: Option<&str>,
) -> Result<String, String> {
    let validated = validate_expected_download(path, expected, cancel_name);
    ensure_optional_cancel_not_requested(cancel_name)?;
    validated.map_err(|error| format!("同名文件冲突 {}: {}", file_name, error))
}

fn require_online_mod_archive_name(
    game_dir: &str,
    instance: &str,
    file_name: &str,
    loader: &str,
    mc_version: &str,
) -> Result<(), String> {
    use crate::mod_analyzer::{instance_accepts_legacy_forge_zip, is_mod_archive_name, legacy_forge_accepts_zip};
    if is_mod_archive_name(file_name, false)
        || (crate::mod_analyzer::is_zip_archive_name(file_name)
            && legacy_forge_accepts_zip(loader, mc_version)
            && instance_accepts_legacy_forge_zip(&resolve_game_dir(game_dir), instance))
    {
        Ok(())
    } else {
        // 只有旧版 Forge 把 ZIP 当作 Mod 加载。
        Err(format!("在线 Mod 必须是 JAR 文件（旧版 Forge 例外）: {file_name}"))
    }
}

fn require_legacy_mod_contents(path: &Path, file_name: &str) -> Result<(), String> {
    if crate::mod_analyzer::is_zip_archive_name(file_name)
        && !crate::mod_analyzer::is_legacy_forge_zip_mod(path)?
    {
        return Err(format!("ZIP 内没有可识别的旧版 Forge Mod: {file_name}"));
    }
    Ok(())
}

fn validate_existing_dependency(
    path: &Path,
    file_name: &str,
    expected: &ExpectedDownloadFile,
    cancel_name: Option<&str>,
) -> Result<String, String> {
    // 同名同大小只说明长度相同，不能将原有文件登记为某个平台前置。
    if expected.sha1.is_none() {
        return Err(format!(
            "同名文件冲突 {}: 前置缺少可比对的 SHA-1",
            file_name
        ));
    }
    validate_existing_download(path, file_name, expected, cancel_name)
}

fn validate_new_download(
    path: &std::path::Path,
    file_name: &str,
    expected: &ExpectedDownloadFile,
    cancel_name: Option<&str>,
) -> Result<String, String> {
    let validated = validate_expected_download(path, expected, cancel_name);
    ensure_optional_cancel_not_requested(cancel_name)?;
    validated.map_err(|error| format!("下载文件校验失败 {}: {}", file_name, error))
}

fn validate_expected_download(
    path: &std::path::Path,
    expected: &ExpectedDownloadFile,
    cancel_name: Option<&str>,
) -> Result<String, String> {
    ensure_optional_cancel_not_requested(cancel_name)?;
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    if expected.size.is_none() && expected.sha1.is_none() {
        return Err("下载源没有提供可核验的哈希或大小".to_string());
    }
    if let Some(expected_size) = expected.size {
        let actual_size = std::fs::metadata(path)
            .map_err(|e| format!("读取文件失败: {}", e))?
            .len();
        if actual_size != expected_size {
            return Err(format!(
                "大小不匹配（实际 {}，需要 {}）",
                actual_size, expected_size
            ));
        }
    }
    let actual_sha1 = hash_online_file(path, cancel_name)?;
    if expected
        .sha1
        .as_deref()
        .is_some_and(|expected| !actual_sha1.eq_ignore_ascii_case(expected))
    {
        return Err("SHA-1 不匹配".to_string());
    }
    Ok(actual_sha1)
}

#[derive(serde::Serialize, Clone)]
pub struct OnlineModVersionInfo {
    pub version_id: String,
    pub version_name: String,
    pub mc_versions: String,
    pub mc_version: String,
    pub loaders: String,
    pub loader: String,
    pub file_name: String,
    pub file_size: u64,
    pub date: String,
    pub source: String,
}

#[tauri::command]
pub async fn get_online_mod_versions(
    project_id: String,
    loader: String,
    project_type: Option<String>,
    mc_version: Option<String>,
) -> Result<Vec<OnlineModVersionInfo>, String> {
    let ptype = project_type.unwrap_or_else(|| "mod".to_string());
    tokio::task::spawn_blocking(move || {
        get_online_mod_versions_blocking(
            &project_id,
            &loader,
            &ptype,
            mc_version.as_deref().unwrap_or_default(),
        )
    })
    .await
    .map_err(|e| format!("任务失败: {}", e))?
}

#[derive(serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum OnlineModDownloadErrorKind {
    Cancelled,
    RollbackFailed,
    Error,
}

#[derive(serde::Serialize)]
pub struct OnlineModDownloadError {
    kind: OnlineModDownloadErrorKind,
    message: String,
}

#[derive(serde::Serialize)]
pub struct OnlineModDownloadResult {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl From<String> for OnlineModDownloadError {
    fn from(message: String) -> Self {
        let kind = if message == "用户取消下载" {
            OnlineModDownloadErrorKind::Cancelled
        } else {
            OnlineModDownloadErrorKind::Error
        };
        Self { kind, message }
    }
}

impl From<&str> for OnlineModDownloadError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

#[tauri::command]
pub async fn download_online_mod(
    app: tauri::AppHandle,
    game_dir: String,
    name: String,
    project_id: String,
    mc_version: String,
    loader: String,
    project_type: Option<String>,
    version_id: Option<String>,
    progress_id: Option<String>,
    expected_instance_identity: String,
    java_path: Option<String>,
) -> Result<OnlineModDownloadResult, OnlineModDownloadError> {
    let ptype = project_type.unwrap_or_else(|| "mod".to_string());
    let cancel_name = online_mod_cancel_key(&game_dir, &name, &project_id, version_id.as_deref());
    let cancel_guard = OnlineModCancelGuard::register(&cancel_name, progress_id.as_deref(), Some(&game_dir))?;
    let result = tokio::task::spawn_blocking(move || {
        // 即使 invoke 提前结束，注册也要持续到写盘事务及回滚完成。
        let _cancel_guard = cancel_guard;
        let on_commit = || {
            let _ = tauri::Emitter::emit(
                &app,
                "online-mod-download-progress",
                serde_json::json!({
                    "gameDir": &game_dir,
                    "name": &name,
                    "projectId": &project_id,
                    "versionId": &version_id,
                    "taskId": &progress_id,
                    "stage": "committing",
                }),
            );
        };
        download_online_mod_blocking(
            &game_dir,
            &name,
            &project_id,
            &mc_version,
            &loader,
            &ptype,
            version_id.as_deref(),
            &cancel_name,
            &expected_instance_identity,
            &on_commit,
            java_path.as_deref(),
        )
    })
    .await;
    result.map_err(|e| format!("任务失败: {}", e))?
}

pub(crate) fn get_online_mod_versions_blocking(
    project_id: &str,
    loader: &str,
    project_type: &str,
    mc_version: &str,
) -> Result<Vec<OnlineModVersionInfo>, String> {
    let http = reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) oaoi-launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;

    if let Some(cf_id) = project_id.strip_prefix("cf_") {
        return get_curseforge_versions(&http, cf_id, loader, project_type, mc_version);
    }
    get_modrinth_versions(&http, project_id, loader, project_type, mc_version)
}

struct OnlineModRuntime<'a> {
    mc_version: &'a str,
    loader: &'a str,
    sources: &'a [crate::instance::VersionConfigSnapshot],
    java: &'a crate::mod_analyzer::ModJavaRuntime,
}

fn download_online_mod_blocking(
    game_dir: &str,
    name: &str,
    project_id: &str,
    mc_version: &str,
    loader: &str,
    project_type: &str,
    version_id: Option<&str>,
    cancel_name: &str,
    expected_instance_identity: &str,
    on_commit: &dyn Fn(),
    java_path: Option<&str>,
) -> Result<OnlineModDownloadResult, OnlineModDownloadError> {
    let java = crate::mod_analyzer::probe_mod_java_runtime(game_dir, java_path);
    let mutation_lock = crate::mod_manager::mod_mutation_lock(game_dir, name)?;
    let _mutation_guard = wait_for_online_mod_lock(&mutation_lock, cancel_name)?;
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let instance_dir = version_dir(&game_root, &safe_name);
    let instance_identity =
        crate::mod_update::require_instance_directory_token(&instance_dir, expected_instance_identity)?;
    crate::mod_manager::ensure_instance_not_running(game_dir, &safe_name)?;
    let (_, version_sources) =
        crate::instance::load_version_json_preserving_library_rules(&game_root, &safe_name)?;
    let initial_configs = crate::fabric_upgrade::lock_current_version_sources(&version_sources)?;
    let runtime = crate::instance::load_merged_version_json(&game_root, &safe_name)?;
    let actual_mc_version = crate::instance::infer_mc_version(&runtime.json);
    let (actual_loader, _) = crate::instance::detect_loader(&runtime.json, &safe_name);
    if mc_version != actual_mc_version || !loader.eq_ignore_ascii_case(&actual_loader) {
        return Err("实例的 Minecraft 版本或加载器已变化，请刷新后重新选择下载版本".into());
    }
    let mc_version = actual_mc_version.as_str();
    let loader = actual_loader.as_str();
    drop(initial_configs);
    let runtime = OnlineModRuntime { mc_version, loader, sources: &version_sources, java: &java };
    let mods_dir = instance_dir.join("mods");
    let recovery =
        crate::mod_update::recover_mod_transactions_before_online_download(
        &game_root, &safe_name, &mods_dir,
    )?;
    let http = reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(60))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) oaoi-launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;
    ensure_not_cancelled(cancel_name)?;

    if let Some(cf_id) = project_id.strip_prefix("cf_") {
        return download_from_curseforge(
            &http,
            game_dir,
            name,
            cf_id,
            &runtime,
            project_type,
            version_id,
            cancel_name,
            instance_identity,
            recovery.source_warning,
            on_commit,
        );
    }

    // 搜索结果提供大小写敏感的 Base62 ID，slug 只用于名称匹配。
    let version = if let Some(vid) = version_id.filter(|v| !v.is_empty()) {
        let url = format!("https://api.modrinth.com/v2/version/{}", vid);
        ensure_not_cancelled(cancel_name)?;
        let resp = http
            .get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .map_err(|e| format!("版本请求失败: {}", e))?;
        ensure_not_cancelled(cancel_name)?;
        if !resp.status().is_success() {
            return Err(format!("版本请求失败: HTTP {}", resp.status()).into());
        }
        let version = resp
            .json::<serde_json::Value>()
            .map_err(|e| format!("解析版本失败: {}", e))?;
        ensure_not_cancelled(cancel_name)?;
        if version["id"].as_str() != Some(vid) || version["project_id"].as_str() != Some(project_id)
        {
            return Err("Modrinth 版本响应与所选项目或版本不匹配".into());
        }
        version
    } else {
        let versions_arr = {
            let try_params = vec![
                (mc_version, loader),
                (mc_version, ""),
            ];
            let mut found: Option<Vec<serde_json::Value>> = None;
            for (ver, ldr) in &try_params {
                ensure_not_cancelled(cancel_name)?;
                let mut url = format!("https://api.modrinth.com/v2/project/{}/version", project_id);
                let mut p = vec![];
                if !ver.is_empty() {
                    p.push(format!("game_versions=[\"{}\"]", ver));
                }
                if !ldr.is_empty() && *ldr != "vanilla" && project_type == "mod" {
                    p.push(format!(
                        "loaders={}",
                        serde_json::json!(compatible_mod_loaders(ldr, mc_version))
                    ));
                }
                if !p.is_empty() {
                    url = format!("{}?{}", url, p.join("&"));
                }
                if let Ok(resp) = http
                    .get(&url)
                    .timeout(std::time::Duration::from_secs(15))
                    .send()
                {
                    ensure_not_cancelled(cancel_name)?;
                    if let Ok(json) = resp.json::<serde_json::Value>() {
                        ensure_not_cancelled(cancel_name)?;
                        if let Some(arr) = json.as_array() {
                            let compatible = arr
                                .iter()
                                .filter(|version| {
                                    version["project_id"].as_str() == Some(project_id)
                                        && modrinth_version_matches_loader(
                                            version,
                                            loader,
                                            project_type,
                                            mc_version,
                                        )
                                        && modrinth_version_matches_game(version, mc_version)
                                })
                                .cloned()
                                .collect::<Vec<_>>();
                            if !compatible.is_empty() {
                                found = Some(compatible);
                                break;
                            }
                        }
                    }
                }
            }
            found.ok_or_else(|| "没有找到匹配的版本".to_string())?
        };
        versions_arr
            .first()
            .cloned()
            .ok_or_else(|| "没有找到匹配的版本".to_string())?
    };
    if !modrinth_version_matches_loader(&version, loader, project_type, mc_version) {
        return Err(format!("所选版本不支持当前 Loader: {}", loader).into());
    }
    if !modrinth_version_matches_game(&version, mc_version) {
        return Err(format!("所选版本不支持当前 Minecraft 版本: {}", mc_version).into());
    }
    let files = version["files"].as_array().ok_or("版本无文件")?;
    let file = files
        .iter()
        .find(|f| f["primary"].as_bool() == Some(true))
        .or_else(|| files.first())
        .ok_or("无下载文件")?;

    let download_url = file["url"].as_str().ok_or("无下载链接")?;
    let file_name = file["filename"].as_str().ok_or("无文件名")?;
    let expected_file = modrinth_expected_file(file);

    let sub_dir = match project_type {
        "resourcepack" => "resourcepacks",
        "shader" => "shaderpacks",
        _ => "mods",
    };
    let mut transaction = ModDownloadTransaction::for_instance(&game_root, &safe_name, &mods_dir);
    transaction.instance_identity = Some(instance_identity);
    transaction.warnings.extend(recovery.source_warning);
    let mut downloaded_mod_paths: Vec<String> = Vec::new();
    let result = (|| -> Result<String, String> {
        let main_result = if sub_dir == "mods" {
            download_mod_with_safe_replacement(
                game_dir,
                name,
                &[download_url.to_string()],
                file_name,
                Some(cancel_name),
                &expected_file,
                loader,
                mc_version,
                "mr",
                project_id,
                version["id"].as_str().or(version_id).ok_or("版本缺少 ID")?,
                &mut transaction,
            )?
            .0
        } else {
            do_download_to_dir(
                &http,
                game_dir,
                name,
                download_url,
                file_name,
                sub_dir,
                Some(cancel_name),
                &expected_file,
                &mut transaction,
            )?
        };
        if sub_dir != "mods" {
            let selected = SelectedModVersion::new(
                "mr",
                project_id,
                version["id"].as_str().or(version_id).ok_or("版本缺少 ID")?,
                &version_dir(&game_root, &safe_name)
                    .join(sub_dir)
                    .join(file_name),
            );
            transaction.check_selected_version(&selected)?;
            transaction.record_selected_version(selected);
        }
        push_downloaded_mod_path(&mut downloaded_mod_paths, sub_dir, file_name);

        let mut dep_names: Vec<String> = Vec::new();
        let mut dep_errors: Vec<String> = Vec::new();
        let mut visited_deps: HashSet<String> = HashSet::new();
        let mut installed_dependencies = InstalledDependencyIndex::load_for_game(
            &game_root, &safe_name, &mods_dir, loader, mc_version,
        )?;
        if sub_dir == "mods" {
            installed_dependencies.record_file_project("mr", project_id, file_name);
        }
        if let Some(version_id) = version["id"].as_str() {
            visited_deps.insert(format!("mr-version:{}", version_id));
        }
        if let Some(deps) = version["dependencies"].as_array() {
            download_modrinth_required_dependencies(
                &http,
                game_dir,
                name,
                mc_version,
                loader,
                deps,
                &mut visited_deps,
                &mut installed_dependencies,
                &mut dep_names,
                &mut dep_errors,
                &mut downloaded_mod_paths,
                0,
                cancel_name,
                &mut transaction,
            )?;
        }
        if !dep_errors.is_empty() {
            return Err(format!("前置依赖下载失败: {}", dep_errors.join("; ")));
        }
        Ok(if dep_names.is_empty() {
            main_result
        } else {
            format!("{} (已自动下载前置: {})", main_result, dep_names.join(", "))
        })
    })();
    let result = finish_verified_online_mod_download(
        result, &mut transaction, cancel_name, on_commit, &runtime,
    )?;
    Ok(complete_online_mod_download(
        &mut transaction, result, game_dir, name, loader, mc_version, downloaded_mod_paths,
    ))
}

fn download_modrinth_required_dependencies(
    http: &reqwest::blocking::Client,
    game_dir: &str,
    name: &str,
    mc_version: &str,
    loader: &str,
    deps: &[serde_json::Value],
    visited: &mut HashSet<String>,
    installed: &mut InstalledDependencyIndex,
    dep_names: &mut Vec<String>,
    dep_errors: &mut Vec<String>,
    downloaded_mod_paths: &mut Vec<String>,
    depth: usize,
    cancel_name: &str,
    transaction: &mut ModDownloadTransaction,
) -> Result<(), String> {
    let safe_name = safe_path_name(name, "版本名")?;
    let game_root = resolve_game_dir(game_dir);
    let mods_dir = version_dir(&game_root, &safe_name).join("mods");

    for dep in deps {
        if is_cancelled(Some(cancel_name)) {
            dep_errors.push("用户取消下载".to_string());
            break;
        }

        let dep_type = dep["dependency_type"].as_str().unwrap_or("");
        if dep_type != "required" {
            continue;
        }

        let (dep_project_id, dep_version_id) = modrinth_dependency_ids(dep);
        if dep_project_id.is_none() && dep_version_id.is_none() {
            dep_errors.push("Modrinth 前置缺少 project_id 和 version_id".to_string());
            continue;
        }
        // 缓存路径、摘要和兼容性已经在本地索引中核对；精确版本仍需解析并校验。
        if dep_version_id.is_none()
            && dep_project_id.is_some_and(|id| installed.has_project("mr", id))
        {
            continue;
        }
        // 深度上限只限制继续解析，叶节点和已满足的前置仍可通过。
        if depth >= MAX_DEPENDENCY_DEPTH {
            dep_errors.push("前置依赖层级过深，已停止继续解析".to_string());
            break;
        }
        let dep_label = dep_project_id.or(dep_version_id).unwrap_or("未知前置");

        eprintln!("[dep] 检查前置依赖: {}", dep_label);

        match resolve_modrinth_dependency_version(
            http,
            dep,
            dep_project_id,
            mc_version,
            loader,
            cancel_name,
        ) {
            Ok((dep_version, dep_project)) => {
                if let Err(e) = download_modrinth_dependency_version(
                    http,
                    game_dir,
                    name,
                    mc_version,
                    loader,
                    dep_project_id,
                    dep_version_id,
                    dep_version,
                    dep_project,
                    &mods_dir,
                    visited,
                    installed,
                    dep_names,
                    dep_errors,
                    downloaded_mod_paths,
                    depth,
                    cancel_name,
                    transaction,
                ) {
                    dep_errors.push(format!("{}: {}", dep_label, e));
                }
            }
            Err(e) => dep_errors.push(format!("{}: {}", dep_label, e)),
        }
    }

    Ok(())
}

fn modrinth_dependency_ids(dep: &serde_json::Value) -> (Option<&str>, Option<&str>) {
    let project_id = dep["project_id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let version_id = dep["version_id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    (project_id, version_id)
}

fn installed_mod_satisfies_modrinth_dependency(
    requested_version_id: Option<&str>,
    project_id: &str,
    installed: &InstalledDependencyIndex,
) -> bool {
    if requested_version_id.is_some_and(|id| !id.trim().is_empty()) {
        return false;
    }
    !project_id.is_empty() && installed.has_project("mr", project_id)
}

fn resolve_modrinth_dependency_version(
    http: &reqwest::blocking::Client,
    dep: &serde_json::Value,
    dep_project_id: Option<&str>,
    mc_version: &str,
    loader: &str,
    cancel_name: &str,
) -> Result<(serde_json::Value, DependencyProjectType), String> {
    resolve_modrinth_dependency_with_fetch(dep, dep_project_id, mc_version, loader, |url| {
        fetch_dependency_json(http, url, false, cancel_name)
    })
}

fn resolve_modrinth_dependency_with_fetch(
    dep: &serde_json::Value,
    dep_project_id: Option<&str>,
    mc_version: &str,
    loader: &str,
    mut fetch: impl FnMut(&str) -> Result<serde_json::Value, String>,
) -> Result<(serde_json::Value, DependencyProjectType), String> {
    let (_, version_id) = modrinth_dependency_ids(dep);
    // 精确依赖可能只有版本 ID，项目归属必须以对应版本的响应为准。
    let exact_version = version_id
        .map(|id| fetch(&format!("https://api.modrinth.com/v2/version/{}", id)))
        .transpose()?;
    let project_id = if let Some(version) = exact_version.as_ref() {
        if version["id"].as_str() != version_id {
            return Err("Modrinth 前置版本响应与请求不匹配".to_string());
        }
        let project_id = version["project_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("Modrinth 前置版本缺少项目 ID")?;
        if dep_project_id.is_some_and(|id| id != project_id) {
            return Err("Modrinth 前置版本不属于声明的项目".to_string());
        }
        project_id
    } else {
        dep_project_id.ok_or("Modrinth 前置缺少项目 ID")?
    };
    let project = fetch(&format!(
        "https://api.modrinth.com/v2/project/{}",
        project_id
    ))?;
    if project["id"].as_str() != Some(project_id) {
        return Err("Modrinth 前置项目响应与请求不匹配".to_string());
    }
    let kind = DependencyProjectType::from_modrinth(&project)?;
    let version = if let Some(version) = exact_version {
        version
    } else {
        let url = modrinth_dependency_version_url(dep, Some(project_id), mc_version, loader, kind)?;
        let versions = fetch(&url)?;
        versions
            .as_array()
            .and_then(|items| {
                items.iter().find(|version| {
                    version["project_id"].as_str() == Some(project_id)
                        && modrinth_version_matches_game(version, mc_version)
                        && modrinth_version_matches_loader(
                            version,
                            loader,
                            kind.as_str(),
                            mc_version,
                        )
                })
            })
            .cloned()
            .ok_or_else(|| "没有找到匹配的前置版本".to_string())?
    };
    Ok((version, kind))
}

fn modrinth_dependency_version_url(
    dep: &serde_json::Value,
    dep_project_id: Option<&str>,
    mc_version: &str,
    loader: &str,
    project_type: DependencyProjectType,
) -> Result<String, String> {
    let (_, dep_version_id) = modrinth_dependency_ids(dep);
    let dep_version_url = if let Some(vid) = dep_version_id {
        format!("https://api.modrinth.com/v2/version/{}", vid)
    } else {
        let dep_project_id =
            dep_project_id.ok_or_else(|| "Modrinth 前置缺少可解析的项目 ID".to_string())?;
        let mut url = format!(
            "https://api.modrinth.com/v2/project/{}/version",
            dep_project_id
        );
        let mut params = Vec::new();
        if !mc_version.is_empty() {
            params.push(format!("game_versions=[\"{}\"]", mc_version));
        }
        if project_type == DependencyProjectType::Mod && !loader.is_empty() && loader != "vanilla" {
            params.push(format!(
                "loaders={}",
                serde_json::json!(compatible_mod_loaders(loader, mc_version))
            ));
        }
        if !params.is_empty() {
            url = format!("{}?{}", url, params.join("&"));
        }
        url
    };
    Ok(dep_version_url)
}

fn download_modrinth_dependency_version(
    http: &reqwest::blocking::Client,
    game_dir: &str,
    name: &str,
    mc_version: &str,
    loader: &str,
    requested_project_id: Option<&str>,
    requested_version_id: Option<&str>,
    dep_version: serde_json::Value,
    project: DependencyProjectType,
    mods_dir: &std::path::Path,
    visited: &mut HashSet<String>,
    installed: &mut InstalledDependencyIndex,
    dep_names: &mut Vec<String>,
    dep_errors: &mut Vec<String>,
    downloaded_mod_paths: &mut Vec<String>,
    depth: usize,
    cancel_name: &str,
    transaction: &mut ModDownloadTransaction,
) -> Result<(), String> {
    ensure_not_cancelled(cancel_name)?;
    if !modrinth_version_matches_game(&dep_version, mc_version)
        || !modrinth_version_matches_loader(&dep_version, loader, project.as_str(), mc_version)
    {
        return Err(format!(
            "前置版本不支持当前 Minecraft/Loader: {} / {}",
            mc_version, loader
        ));
    }
    let is_mod = project == DependencyProjectType::Mod;
    let sub_dir = project.sub_dir();
    let dep_project_id = dep_version["project_id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or(requested_project_id)
        .unwrap_or("");
    if let (Some(requested), Some(resolved)) = (
        requested_version_id.filter(|id| !id.trim().is_empty()),
        dep_version["id"].as_str(),
    ) {
        if requested.trim() != resolved.trim() {
            return Err(format!(
                "前置版本响应不匹配：请求 {}，返回 {}",
                requested, resolved
            ));
        }
    }
    let dep_key = dep_version["id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .or(requested_version_id)
        .map(|id| format!("mr-version:{}", id))
        .unwrap_or_else(|| format!("mr-project:{}", dep_project_id));
    let exact_version_requested = requested_version_id.is_some_and(|id| !id.trim().is_empty());
    let first_visit = visited.insert(dep_key);
    // 精确要求即使已经遍历过也要登记约束，避免先按项目选择后漏掉版本锁定。
    if !first_visit && !exact_version_requested {
        return Ok(());
    }
    // 无精确版本要求时保留本事务已选资源，不能展开另一个远端候选的依赖。
    if !is_mod && !exact_version_requested && transaction.has_selected_project("mr", dep_project_id)
    {
        return Ok(());
    }
    let already_installed = is_mod
        && installed_mod_satisfies_modrinth_dependency(
            requested_version_id,
            dep_project_id,
            installed,
        );
    if already_installed {
        // 本地保留版本的依赖不能用远端另一个候选版本的依赖列表代替。
        eprintln!(
            "[dep] 保留已安装前置，不展开远端候选依赖: {}",
            dep_project_id
        );
        return Ok(());
    }

    let dep_files = dep_version["files"]
        .as_array()
        .ok_or_else(|| "前置版本没有文件列表".to_string())?;
    let dep_file = dep_files
        .iter()
        .find(|file| file["primary"].as_bool() == Some(true))
        .or_else(|| dep_files.first())
        .ok_or_else(|| "前置版本没有可下载文件".to_string())?;
    let dep_url = dep_file["url"]
        .as_str()
        .ok_or_else(|| "前置版本没有下载链接".to_string())?;
    let dep_fname = dep_file["filename"]
        .as_str()
        .ok_or_else(|| "前置版本没有文件名".to_string())?;
    let safe_dep_fname = safe_path_name(dep_fname, "文件名")?;
    let expected_file = modrinth_expected_file(dep_file);
    if is_mod {
        require_online_mod_archive_name(game_dir, name, &safe_dep_fname, loader, mc_version)?;
    }

    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let dep_path = version_dir(&game_root, &safe_name)
        .join(sub_dir)
        .join(&safe_dep_fname);
    let selected_resource = if !is_mod {
        let version_id = dep_version["id"]
            .as_str()
            .or(requested_version_id)
            .filter(|id| !id.trim().is_empty())
            .ok_or("前置资源版本缺少 ID")?;
        let selected = SelectedModVersion::new("mr", dep_project_id, version_id.trim(), &dep_path);
        transaction.check_selected_version(&selected)?;
        Some(selected)
    } else {
        None
    };
    let mut downloaded = false;
    if is_mod && exact_version_requested {
        let (_, was_downloaded) = download_mod_with_safe_replacement(
            game_dir,
            name,
            &[dep_url.to_string()],
            dep_fname,
            Some(cancel_name),
            &expected_file,
            loader,
            mc_version,
            "mr",
            dep_project_id,
            requested_version_id.unwrap_or_default().trim(),
            transaction,
        )?;
        downloaded = was_downloaded;
    } else if dep_path.exists() {
        let sha1 = validate_existing_dependency(&dep_path, dep_fname, &expected_file, Some(cancel_name))?;
        transaction.expect_content_file(&dep_path, &sha1);
        eprintln!("[dep] 前置已存在且校验通过: {}", dep_fname);
    } else {
        do_download_to_dir(
            http,
            game_dir,
            name,
            dep_url,
            dep_fname,
            sub_dir,
            Some(cancel_name),
            &expected_file,
            transaction,
        )
        .map_err(|e| format!("下载前置失败 {}: {}", dep_fname, e))?;
        downloaded = true;
    }

    if is_mod {
        require_legacy_mod_contents(&dep_path, &safe_dep_fname)?;
    }
    if is_mod
        && !installed.retain_dependency_candidate(
            &game_root,
            &safe_name,
            mods_dir,
            loader,
            dep_fname,
            downloaded && !exact_version_requested,
            transaction,
        )?
    {
        return Ok(());
    }
    if is_mod && !exact_version_requested && (downloaded || expected_file.sha1.is_some()) {
        if let Some(version_id) = dep_version["id"].as_str() {
            transaction.record_installed_mod_source(
                &dep_path,
                "mr",
                dep_project_id,
                version_id,
                &[dep_url.to_string()],
                &expected_file,
                Some(cancel_name),
            )?;
        }
    }
    if let Some(selected) = selected_resource {
        transaction.record_selected_version(selected);
    }
    push_downloaded_mod_path(downloaded_mod_paths, sub_dir, dep_fname);
    if downloaded {
        eprintln!("[dep] 已下载前置: {}", dep_fname);
        dep_names.push(dep_fname.to_string());
    }
    if is_mod {
        installed.record_file_project("mr", dep_project_id, dep_fname);
    }

    if !first_visit {
        return Ok(());
    }
    if let Some(child_deps) = dep_version["dependencies"].as_array() {
        download_modrinth_required_dependencies(
            http,
            game_dir,
            name,
            mc_version,
            loader,
            child_deps,
            visited,
            installed,
            dep_names,
            dep_errors,
            downloaded_mod_paths,
            depth + 1,
            cancel_name,
            transaction,
        )?;
    }

    Ok(())
}

fn get_modrinth_versions(
    http: &reqwest::blocking::Client,
    project_id: &str,
    loader: &str,
    project_type: &str,
    mc_version: &str,
) -> Result<Vec<OnlineModVersionInfo>, String> {
    let url = format!("https://api.modrinth.com/v2/project/{}/version", project_id);
    let resp = http
        .get(&url)
        .send()
        .map_err(|e| format!("Modrinth 版本请求失败: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Modrinth 版本请求失败: HTTP {}", resp.status()));
    }
    let json: serde_json::Value = resp.json().map_err(|e| format!("解析版本失败: {}", e))?;
    parse_modrinth_versions(&json, loader, project_type, mc_version)
}

fn parse_modrinth_versions(
    json: &serde_json::Value,
    loader: &str,
    project_type: &str,
    mc_version: &str,
) -> Result<Vec<OnlineModVersionInfo>, String> {
    let versions = json.as_array().ok_or("版本数据格式错误")?;
    let mut out = Vec::new();
    for item in versions {
        let loaders = json_string_array(&item["loaders"]);
        if !modrinth_version_matches_loader(item, loader, project_type, mc_version) {
            continue;
        }

        let files = match item["files"].as_array() {
            Some(files) => files,
            None => continue,
        };
        let file = match files
            .iter()
            .find(|f| f["primary"].as_bool() == Some(true))
            .or_else(|| files.first())
        {
            Some(file) => file,
            None => continue,
        };

        let game_versions = json_string_array(&item["game_versions"]);
        let first_mc = game_versions.first().cloned().unwrap_or_default();
        let selected_loader = if project_type == "mod"
            && !loader.is_empty()
            && loader != "vanilla"
            && loaders.iter().any(|l| l.eq_ignore_ascii_case(loader))
        {
            loader.to_string()
        } else {
            loaders
                .first()
                .cloned()
                .unwrap_or_else(|| loader.to_string())
        };
        let date = item["date_published"]
            .as_str()
            .map(short_date)
            .unwrap_or_default();

        out.push(OnlineModVersionInfo {
            version_id: item["id"].as_str().unwrap_or("").to_string(),
            version_name: item["version_number"]
                .as_str()
                .unwrap_or("未命名版本")
                .to_string(),
            mc_versions: game_versions.join(", "),
            mc_version: first_mc,
            loaders: loaders.join(", "),
            loader: selected_loader.to_lowercase(),
            file_name: file["filename"].as_str().unwrap_or("").to_string(),
            file_size: file["size"].as_u64().unwrap_or(0),
            date,
            source: "modrinth".to_string(),
        });
    }

    Ok(out)
}

pub(crate) fn compatible_mod_loaders<'a>(loader: &'a str, mc_version: &str) -> Vec<&'a str> {
    if loader.eq_ignore_ascii_case("quilt") {
        vec!["quilt", "fabric"]
    } else if legacy_neoforge_uses_forge_mods(loader, mc_version) {
        vec!["neoforge", "forge"]
    } else {
        vec![loader]
    }
}

pub(crate) fn legacy_neoforge_uses_forge_mods(loader: &str, mc_version: &str) -> bool {
    // 仅分叉初期的 1.20.1 保留 Forge 格式兼容，不能放宽后续 NeoForge 的隔离。
    loader.eq_ignore_ascii_case("neoforge") && mc_version.trim() == "1.20.1"
}

pub(crate) fn mod_loader_is_compatible(
    instance_loader: &str,
    file_loader: &str,
    mc_version: &str,
) -> bool {
    compatible_mod_loaders(instance_loader, mc_version)
        .iter()
        .any(|candidate| file_loader.eq_ignore_ascii_case(candidate))
}

pub(crate) fn modrinth_version_matches_loader(
    version: &serde_json::Value,
    loader: &str,
    project_type: &str,
    mc_version: &str,
) -> bool {
    if project_type != "mod" || loader.is_empty() || loader.eq_ignore_ascii_case("vanilla") {
        return true;
    }
    version["loaders"].as_array().is_some_and(|loaders| {
        loaders.iter().any(|item| {
            item.as_str().is_some_and(|value| {
                mod_loader_is_compatible(loader, value, mc_version)
                    && (!legacy_neoforge_uses_forge_mods(loader, mc_version)
                        || !value.eq_ignore_ascii_case("forge")
                        || modrinth_version_matches_game(version, mc_version))
            })
        })
    })
}

pub(crate) fn modrinth_version_matches_game(version: &serde_json::Value, mc_version: &str) -> bool {
    let mc_version = mc_version.trim();
    mc_version.is_empty()
        || version["game_versions"].as_array().is_some_and(|versions| {
            versions
                .iter()
                .any(|item| item.as_str() == Some(mc_version))
        })
}

fn curseforge_versions_url(
    cf_id: &str,
    loader: &str,
    project_type: &str,
    mc_version: &str,
    index: usize,
) -> String {
    let mut url = format!(
        "https://api.curseforge.com/v1/mods/{}/files?pageSize=50&index={}",
        cf_id, index
    );
    let loader_type = curseforge_loader_type(loader);
    if loader_type != "0"
        && project_type == "mod"
        && compatible_mod_loaders(loader, mc_version).len() == 1
    {
        url.push_str(&format!("&modLoaderType={}", loader_type));
    }
    if !mc_version.trim().is_empty() {
        url.push_str("&gameVersion=");
        url.push_str(&urlencoding::encode(mc_version.trim()));
    }
    url
}

fn next_curseforge_versions_index(
    json: &serde_json::Value,
    index: usize,
    count: usize,
) -> Result<Option<usize>, String> {
    if count == 0 {
        return Ok(None);
    }
    if json["pagination"]["index"]
        .as_u64()
        .is_some_and(|value| value != index as u64)
    {
        return Err("CurseForge 返回了不匹配的分页位置".to_string());
    }
    let next = index + count;
    if let Some(total) = json["pagination"]["totalCount"].as_u64() {
        if next as u64 >= total {
            return Ok(None);
        }
    } else if count < 50 {
        return Ok(None);
    }
    // CurseForge 要求 index 与 pageSize 之和不超过 10000。
    if next > 9950 {
        return Err("CurseForge 兼容文件超过分页上限，请缩小版本筛选范围".to_string());
    }
    Ok(Some(next))
}

fn get_curseforge_versions(
    http: &reqwest::blocking::Client,
    cf_id: &str,
    loader: &str,
    project_type: &str,
    mc_version: &str,
) -> Result<Vec<OnlineModVersionInfo>, String> {
    collect_curseforge_versions(loader, project_type, mc_version, |index| {
        let url = curseforge_versions_url(cf_id, loader, project_type, mc_version, index);
        let resp = http
            .get(&url)
            .header("x-api-key", &cf_api_key())
            .header("Accept", "application/json")
            .send()
            .map_err(|e| format!("CurseForge 版本请求失败: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!("CurseForge 版本请求失败: HTTP {}", resp.status()));
        }
        resp.json().map_err(|e| format!("解析版本失败: {}", e))
    })
}

fn collect_curseforge_versions(
    loader: &str,
    project_type: &str,
    mc_version: &str,
    mut fetch_page: impl FnMut(usize) -> Result<serde_json::Value, String>,
) -> Result<Vec<OnlineModVersionInfo>, String> {
    let mut out = Vec::new();
    let mut index = 0;
    loop {
        let page: Result<_, String> = (|| {
            let json = fetch_page(index)?;
            let data = json["data"].as_array().ok_or("版本数据格式错误")?;
            let next = next_curseforge_versions_index(&json, index, data.len())?;
            out.extend(
                data.iter()
                    .filter(|file| curseforge_file_matches_instance(file, mc_version, loader, project_type))
                    .filter_map(|file| curseforge_file_to_version_info(file, loader)),
            );
            Ok(next)
        })();

        match page {
            Ok(Some(next)) => index = next,
            Ok(None) => break,
            // 保留已经核对过的兼容版本。没有可用结果时仍向界面返回原错误。
            Err(error) if !out.is_empty() => {
                eprintln!("[cf] 版本分页在位置 {} 中断，返回已读取的版本: {}", index, error);
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(out)
}

fn curseforge_file_to_version_info(
    file: &serde_json::Value,
    preferred_loader: &str,
) -> Option<OnlineModVersionInfo> {
    let game_versions = json_string_array(&file["gameVersions"]);
    let mc_versions: Vec<String> = game_versions
        .iter()
        .filter(|v| is_minecraft_version(v))
        .cloned()
        .collect();
    let loaders: Vec<String> = game_versions
        .iter()
        .filter_map(|v| normalize_loader_name(v))
        .collect();
    let file_id = file["id"].as_u64()?.to_string();
    let file_name = file["fileName"].as_str().unwrap_or("").to_string();
    let version_name = file["displayName"]
        .as_str()
        .filter(|v| !v.is_empty())
        .unwrap_or(&file_name)
        .to_string();
    let loader = if !preferred_loader.is_empty() && preferred_loader != "vanilla" {
        preferred_loader.to_string()
    } else {
        loaders.first().cloned().unwrap_or_default()
    };

    Some(OnlineModVersionInfo {
        version_id: file_id,
        version_name,
        mc_versions: mc_versions.join(", "),
        mc_version: mc_versions.first().cloned().unwrap_or_default(),
        loaders: loaders.join(", "),
        loader,
        file_name,
        file_size: file["fileLength"].as_u64().unwrap_or(0),
        date: file["fileDate"]
            .as_str()
            .map(short_date)
            .unwrap_or_default(),
        source: "curseforge".to_string(),
    })
}

fn fetch_curseforge_file(
    http: &reqwest::blocking::Client,
    cf_id: &str,
    file_id: &str,
    cancel_name: &str,
) -> Result<serde_json::Value, String> {
    let cf_id = cf_id
        .parse::<u64>()
        .map_err(|_| "CurseForge 项目 ID 无效")?;
    let file_id = file_id
        .parse::<u64>()
        .map_err(|_| "CurseForge 文件 ID 无效")?;
    if cf_id == 0 || file_id == 0 {
        return Err("CurseForge 项目或文件 ID 无效".to_string());
    }
    let url = format!(
        "https://api.curseforge.com/v1/mods/{}/files/{}",
        cf_id, file_id
    );
    ensure_not_cancelled(cancel_name)?;
    let resp = http
        .get(&url)
        .timeout(std::time::Duration::from_secs(15))
        .header("x-api-key", &cf_api_key())
        .header("Accept", "application/json")
        .send()
        .map_err(|e| format!("CurseForge 文件请求失败: {}", e))?;
    ensure_not_cancelled(cancel_name)?;
    if !resp.status().is_success() {
        return Err(format!("CurseForge 文件请求失败: HTTP {}", resp.status()));
    }
    let json: serde_json::Value = resp.json().map_err(|e| format!("解析文件失败: {}", e))?;
    ensure_not_cancelled(cancel_name)?;
    let file = &json["data"];
    if file["modId"].as_u64() != Some(cf_id) || file["id"].as_u64() != Some(file_id) {
        return Err("CurseForge 文件响应与所选项目或版本不匹配".to_string());
    }
    Ok(file.clone())
}

fn json_string_array(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter(|v| !v.trim().is_empty())
                .map(|v| v.trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn short_date(value: &str) -> String {
    value.chars().take(10).collect()
}

fn is_minecraft_version(value: &str) -> bool {
    value
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
}

fn normalize_loader_name(value: &str) -> Option<String> {
    match value.to_lowercase().as_str() {
        "forge" => Some("forge".to_string()),
        "fabric" => Some("fabric".to_string()),
        "quilt" => Some("quilt".to_string()),
        "neoforge" | "neo forge" => Some("neoforge".to_string()),
        _ => None,
    }
}

fn curseforge_loader_type(loader: &str) -> &'static str {
    match loader {
        "forge" => "1",
        "fabric" => "4",
        "quilt" => "5",
        "neoforge" => "6",
        _ => "0",
    }
}

fn curseforge_cdn_urls(file_id: u64, file_name: &str) -> Vec<String> {
    if file_id == 0 || file_name.is_empty() {
        return Vec::new();
    }
    let encoded_name = urlencoding::encode(file_name);
    vec![
        format!(
            "https://edge.forgecdn.net/files/{}/{}/{}",
            file_id / 1000,
            file_id % 1000,
            encoded_name
        ),
        format!(
            "https://mediafilez.forgecdn.net/files/{}/{}/{}",
            file_id / 1000,
            file_id % 1000,
            encoded_name
        ),
    ]
}

fn curseforge_download_candidates(
    file_id: u64,
    file_name: &str,
    api_download_url: &str,
) -> Vec<String> {
    let mut urls = Vec::new();
    for url in curseforge_cdn_urls(file_id, file_name) {
        push_unique_download_url(&mut urls, url);
    }
    if !api_download_url.is_empty() {
        push_unique_download_url(&mut urls, api_download_url.to_string());
    }
    urls
}

fn push_unique_download_url(urls: &mut Vec<String>, url: String) {
    let normalized = url.trim();
    if !normalized.is_empty() && !urls.iter().any(|existing| existing == normalized) {
        urls.push(normalized.to_string());
    }
}

fn do_download_to_dir_with_fallbacks(
    _http: &reqwest::blocking::Client,
    game_dir: &str,
    name: &str,
    download_urls: &[String],
    file_name: &str,
    sub_dir: &str,
    cancel_name: Option<&str>,
    expected_file: &ExpectedDownloadFile,
    transaction: &mut ModDownloadTransaction,
) -> Result<String, String> {
    download_to_dir_with_candidates(
        game_dir,
        name,
        download_urls,
        file_name,
        sub_dir,
        cancel_name,
        expected_file,
        transaction,
    )
}

fn download_from_curseforge(
    http: &reqwest::blocking::Client,
    game_dir: &str,
    name: &str,
    cf_id: &str,
    runtime: &OnlineModRuntime<'_>,
    project_type: &str,
    version_id: Option<&str>,
    cancel_name: &str,
    instance_identity: crate::mod_update::InstanceDirectoryIdentity,
    recovery_warning: Option<String>,
    on_commit: &dyn Fn(),
) -> Result<OnlineModDownloadResult, OnlineModDownloadError> {
    let (mc_version, loader) = (runtime.mc_version, runtime.loader);
    ensure_not_cancelled(cancel_name)?;
    let loader_type = curseforge_loader_type(loader);
    let file = if let Some(file_id) = version_id.filter(|v| !v.is_empty()) {
        fetch_curseforge_file(http, cf_id, file_id, cancel_name)?
    } else {
        resolve_curseforge_compatible_file_with_fetch(
            cf_id,
            mc_version,
            loader,
            project_type,
            |url| fetch_dependency_json(http, url, true, cancel_name),
        )?
    };
    if !curseforge_file_matches_instance(&file, mc_version, loader, project_type) {
        return Err(format!(
            "所选版本不支持当前 Minecraft/Loader: {} / {}",
            mc_version, loader
        ).into());
    }
    let file_name = file["fileName"].as_str().ok_or("无文件名")?;
    let file_id = file["id"].as_u64().unwrap_or(0);
    let api_download_url = file["downloadUrl"].as_str().unwrap_or("");
    let expected_file = curseforge_expected_file(&file);
    let download_urls = curseforge_download_candidates(file_id, file_name, api_download_url);
    if download_urls.is_empty() {
        return Err("此 Mod 没有可用下载地址，请从 CurseForge 网站手动下载".into());
    }

    let sub_dir = match project_type {
        "resourcepack" => "resourcepacks",
        "shader" => "shaderpacks",
        _ => "mods",
    };
    let project_id = cf_id.parse::<u64>().ok();
    let class_id = project_id
        .and_then(|id| {
            let url = format!("https://api.curseforge.com/v1/mods/{id}");
            match fetch_dependency_json(http, &url, true, cancel_name) {
                Ok(project) if project["data"]["id"].as_u64() == Some(id) => {
                    project["data"]["classId"].as_u64()
                }
                Ok(_) => {
                    eprintln!("[mod-download] CurseForge 主项目响应与所选项目不匹配: {id}");
                    None
                }
                Err(error) => {
                    eprintln!("[mod-download] 读取 CurseForge 主项目类别失败: {error}");
                    None
                }
            }
        })
        .filter(|class| matches!(*class, 6 | 12 | 6552));
    ensure_not_cancelled(cancel_name)?;
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let mods_dir = version_dir(&game_root, &safe_name).join("mods");
    let mut transaction = ModDownloadTransaction::for_instance(&game_root, &safe_name, &mods_dir);
    transaction.instance_identity = Some(instance_identity);
    transaction.warnings.extend(recovery_warning);
    let mut downloaded_mod_paths: Vec<String> = Vec::new();
    let result = (|| -> Result<String, String> {
        let main_result = if sub_dir == "mods" {
            download_mod_with_safe_replacement(
                game_dir,
                name,
                &download_urls,
                file_name,
                Some(cancel_name),
                &expected_file,
                loader,
                mc_version,
                "cf",
                cf_id,
                &file_id.to_string(),
                &mut transaction,
            )?
            .0
        } else {
            do_download_to_dir_with_fallbacks(
                http,
                game_dir,
                name,
                &download_urls,
                file_name,
                sub_dir,
                Some(cancel_name),
                &expected_file,
                &mut transaction,
            )?
        };
        if sub_dir != "mods" && file_id != 0 {
            let selected = SelectedModVersion::new(
                "cf",
                cf_id,
                &file_id.to_string(),
                &version_dir(&game_root, &safe_name)
                    .join(sub_dir)
                    .join(file_name),
            );
            transaction.check_selected_version(&selected)?;
            transaction.record_selected_version(selected);
        }
        if let Some(project_id) = project_id {
            let path = version_dir(&game_root, &safe_name)
                .join(sub_dir)
                .join(file_name);
            transaction.record_curseforge_file_source(path, &file, project_id, class_id);
        }
        push_downloaded_mod_path(&mut downloaded_mod_paths, sub_dir, file_name);

        let mut dep_names: Vec<String> = Vec::new();
        let mut dep_errors: Vec<String> = Vec::new();
        let mut visited_deps: HashSet<String> = HashSet::new();
        let mut installed_dependencies = InstalledDependencyIndex::load_for_game(
            &game_root, &safe_name, &mods_dir, loader, mc_version,
        )?;
        if sub_dir == "mods" {
            installed_dependencies.record_file_project("cf", cf_id, file_name);
        }
        if file_id != 0 {
            visited_deps.insert(format!("cf-file:{}", file_id));
        }
        if let Some(deps) = file["dependencies"].as_array() {
            download_curseforge_required_dependencies(
                http,
                game_dir,
                name,
                mc_version,
                loader_type,
                loader,
                deps,
                &mut visited_deps,
                &mut installed_dependencies,
                &mut dep_names,
                &mut dep_errors,
                &mut downloaded_mod_paths,
                0,
                cancel_name,
                &mut transaction,
            )?;
        }
        if !dep_errors.is_empty() {
            return Err(format!("前置依赖下载失败: {}", dep_errors.join("; ")));
        }
        Ok(if dep_names.is_empty() {
            main_result
        } else {
            format!("{} (已自动下载前置: {})", main_result, dep_names.join(", "))
        })
    })();
    let result = finish_verified_online_mod_download(
        result, &mut transaction, cancel_name, on_commit, runtime,
    )?;
    Ok(complete_online_mod_download(
        &mut transaction, result, game_dir, name, loader, mc_version, downloaded_mod_paths,
    ))
}

fn complete_online_mod_download(
    transaction: &mut ModDownloadTransaction,
    path: String,
    game_dir: &str,
    name: &str,
    loader: &str,
    mc_version: &str,
    downloaded_mod_paths: Vec<String>,
) -> OnlineModDownloadResult {
    transaction.cache_installed_mod_sources(loader, mc_version);
    if let Err(error) = crate::mod_analyzer::spawn_cache_downloaded_mods(
        game_dir.to_string(),
        name.to_string(),
        loader.to_string(),
        downloaded_mod_paths,
        transaction.instance_identity.clone(),
    ) {
        transaction.warnings.push(error);
    }
    let warning = (!transaction.warnings.is_empty()).then(|| transaction.warnings.join("\n"));
    if let Some(warning) = &warning {
        eprintln!("[mod-download] 已提交，附加告警: {warning}");
    }
    OnlineModDownloadResult { path, warning }
}

pub(crate) fn curseforge_file_matches_instance(
    file: &serde_json::Value,
    mc_version: &str,
    loader: &str,
    project_type: &str,
) -> bool {
    let versions = json_string_array(&file["gameVersions"]);
    let game_matches =
        mc_version.trim().is_empty() || versions.iter().any(|version| version == mc_version.trim());
    if !game_matches || project_type != "mod" || loader.is_empty() || loader == "vanilla" {
        return game_matches;
    }
    versions.iter().any(|version| {
        normalize_loader_name(version)
            .is_some_and(|normalized| mod_loader_is_compatible(loader, &normalized, mc_version))
    })
}

fn download_curseforge_required_dependencies(
    http: &reqwest::blocking::Client,
    game_dir: &str,
    name: &str,
    mc_version: &str,
    loader_type: &str,
    loader: &str,
    deps: &[serde_json::Value],
    visited: &mut HashSet<String>,
    installed: &mut InstalledDependencyIndex,
    dep_names: &mut Vec<String>,
    dep_errors: &mut Vec<String>,
    downloaded_mod_paths: &mut Vec<String>,
    depth: usize,
    cancel_name: &str,
    transaction: &mut ModDownloadTransaction,
) -> Result<(), String> {
    let safe_name = safe_path_name(name, "版本名")?;
    let game_root = resolve_game_dir(game_dir);
    let mods_dir = version_dir(&game_root, &safe_name).join("mods");

    for dep in deps {
        if is_cancelled(Some(cancel_name)) {
            dep_errors.push("用户取消下载".to_string());
            break;
        }

        let relation = dep["relationType"].as_i64().unwrap_or(0);
        if relation != 3 {
            continue;
        } // CurseForge 必需依赖

        let dep_mod_id = dep["modId"].as_u64().unwrap_or(0);
        if dep_mod_id == 0 {
            dep_errors.push("CurseForge 前置缺少 modId".to_string());
            continue;
        }

        if installed.has_project("cf", &dep_mod_id.to_string()) {
            continue;
        }
        if depth >= MAX_DEPENDENCY_DEPTH {
            dep_errors.push("前置依赖层级过深，已停止继续解析".to_string());
            break;
        }
        eprintln!("[cf_dep] 检查前置依赖: modId={}", dep_mod_id);

        match resolve_curseforge_dependency_file(http, dep_mod_id, mc_version, loader, cancel_name)
        {
            Ok((dep_file, project_type)) => {
                if let Err(e) = download_curseforge_dependency_file(
                    http,
                    game_dir,
                    name,
                    mc_version,
                    loader_type,
                    loader,
                    dep_mod_id,
                    dep_file,
                    project_type,
                    &mods_dir,
                    visited,
                    installed,
                    dep_names,
                    dep_errors,
                    downloaded_mod_paths,
                    depth,
                    cancel_name,
                    transaction,
                ) {
                    dep_errors.push(format!("{}: {}", dep_mod_id, e));
                }
            }
            Err(e) => dep_errors.push(format!("{}: {}", dep_mod_id, e)),
        }
    }

    Ok(())
}

fn resolve_curseforge_dependency_file(
    http: &reqwest::blocking::Client,
    dep_mod_id: u64,
    mc_version: &str,
    loader: &str,
    cancel_name: &str,
) -> Result<(serde_json::Value, DependencyProjectType), String> {
    resolve_curseforge_dependency_with_fetch(dep_mod_id, mc_version, loader, |url| {
        fetch_dependency_json(http, url, true, cancel_name)
    })
}

fn resolve_curseforge_dependency_with_fetch(
    dep_mod_id: u64,
    mc_version: &str,
    loader: &str,
    mut fetch: impl FnMut(&str) -> Result<serde_json::Value, String>,
) -> Result<(serde_json::Value, DependencyProjectType), String> {
    let project = fetch(&format!(
        "https://api.curseforge.com/v1/mods/{}",
        dep_mod_id
    ))?;
    if project["data"]["id"].as_u64() != Some(dep_mod_id) {
        return Err("CurseForge 前置项目响应与请求不匹配".to_string());
    }
    let kind = DependencyProjectType::from_curseforge(&project["data"])?;
    let file = resolve_curseforge_compatible_file_with_fetch(
        &dep_mod_id.to_string(),
        mc_version,
        loader,
        kind.as_str(),
        &mut fetch,
    )?;
    Ok((file, kind))
}

fn resolve_curseforge_compatible_file_with_fetch(
    project_id: &str,
    mc_version: &str,
    loader: &str,
    project_type: &str,
    mut fetch: impl FnMut(&str) -> Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String> {
    let requested_project_id = project_id
        .parse::<u64>()
        .map_err(|_| "CurseForge 项目 ID 无效")?;
    let mut index = 0;
    loop {
        let url = curseforge_versions_url(project_id, loader, project_type, mc_version, index);
        let json = fetch(&url)?;
        let files = json["data"]
            .as_array()
            .ok_or("CurseForge 文件数据格式错误")?;
        if let Some(file) = files.iter().find(|file| {
            file["modId"].as_u64() == Some(requested_project_id)
                && file["id"].as_u64().is_some_and(|id| id != 0)
                && curseforge_file_matches_instance(file, mc_version, loader, project_type)
        }) {
            return Ok(file.clone());
        }
        // Quilt 的 Fabric 文件可能排在其他平台之后，前置和主文件都必须继续翻页。
        match next_curseforge_versions_index(&json, index, files.len())? {
            Some(next) => index = next,
            None => return Err("没有找到匹配的文件".to_string()),
        }
    }
}

fn download_curseforge_dependency_file(
    http: &reqwest::blocking::Client,
    game_dir: &str,
    name: &str,
    mc_version: &str,
    loader_type: &str,
    loader: &str,
    dep_mod_id: u64,
    dep_file: serde_json::Value,
    project_type: DependencyProjectType,
    mods_dir: &std::path::Path,
    visited: &mut HashSet<String>,
    installed: &mut InstalledDependencyIndex,
    dep_names: &mut Vec<String>,
    dep_errors: &mut Vec<String>,
    downloaded_mod_paths: &mut Vec<String>,
    depth: usize,
    cancel_name: &str,
    transaction: &mut ModDownloadTransaction,
) -> Result<(), String> {
    ensure_not_cancelled(cancel_name)?;
    if !curseforge_file_matches_instance(&dep_file, mc_version, loader, project_type.as_str()) {
        return Err(format!(
            "前置文件不支持当前 Minecraft/Loader: {} / {}",
            mc_version, loader
        ));
    }
    let is_mod = project_type == DependencyProjectType::Mod;
    let sub_dir = project_type.sub_dir();
    let dep_file_id = dep_file["id"].as_u64().unwrap_or(0);
    let dep_key = if dep_file_id != 0 {
        format!("cf-file:{}", dep_file_id)
    } else {
        format!("cf-project:{}", dep_mod_id)
    };
    if !visited.insert(dep_key) {
        return Ok(());
    }

    let dep_fname = dep_file["fileName"]
        .as_str()
        .ok_or_else(|| "前置文件没有文件名".to_string())?;
    let dep_dl_url = dep_file["downloadUrl"].as_str().unwrap_or("");
    let safe_dep_fname = safe_path_name(dep_fname, "文件名")?;
    let expected_file = curseforge_expected_file(&dep_file);
    if is_mod {
        require_online_mod_archive_name(game_dir, name, &safe_dep_fname, loader, mc_version)?;
    }
    let dep_download_urls = curseforge_download_candidates(dep_file_id, dep_fname, dep_dl_url);
    if dep_download_urls.is_empty() {
        return Err(format!("前置没有可用下载地址: {}", dep_fname));
    }

    let project_id = dep_mod_id.to_string();
    if !is_mod && transaction.has_selected_project("cf", &project_id) {
        return Ok(());
    }
    let already_installed = is_mod && installed.has_project("cf", &project_id);
    if already_installed {
        // 只保留本地版本时，不能安装远端候选新增的传递依赖。
        eprintln!("[cf_dep] 保留已安装前置，不展开远端候选依赖: {}", dep_fname);
        return Ok(());
    }
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let dep_path = version_dir(&game_root, &safe_name)
        .join(sub_dir)
        .join(&safe_dep_fname);
    let selected_resource = if !is_mod {
        if dep_file_id == 0 {
            return Err("前置资源文件缺少 ID".to_string());
        }
        let selected =
            SelectedModVersion::new("cf", &project_id, &dep_file_id.to_string(), &dep_path);
        transaction.check_selected_version(&selected)?;
        Some(selected)
    } else {
        None
    };
    let mut downloaded = false;
    if dep_path.exists() {
        let sha1 = validate_existing_dependency(&dep_path, dep_fname, &expected_file, Some(cancel_name))?;
        transaction.expect_content_file(&dep_path, &sha1);
        eprintln!("[cf_dep] 前置已存在且校验通过: {}", dep_fname);
    } else {
        do_download_to_dir_with_fallbacks(
            http,
            game_dir,
            name,
            &dep_download_urls,
            dep_fname,
            sub_dir,
            Some(cancel_name),
            &expected_file,
            transaction,
        )
        .map_err(|e| format!("下载前置失败 {}: {}", dep_fname, e))?;
        downloaded = true;
    }

    if is_mod {
        require_legacy_mod_contents(&dep_path, &safe_dep_fname)?;
    }
    if is_mod
        && !installed.retain_dependency_candidate(
            &game_root, &safe_name, mods_dir, loader, dep_fname, downloaded, transaction,
        )?
    {
        return Ok(());
    }
    if is_mod && (downloaded || expected_file.sha1.is_some()) {
        transaction.record_installed_mod_source(
            &dep_path,
            "cf",
            &project_id,
            &dep_file_id.to_string(),
            &dep_download_urls,
            &expected_file,
            Some(cancel_name),
        )?;
    }
    if let Some(selected) = selected_resource {
        transaction.record_selected_version(selected);
    }
    transaction.record_curseforge_file_source(
        dep_path,
        &dep_file,
        dep_mod_id,
        curseforge_content_class_id(sub_dir),
    );
    push_downloaded_mod_path(downloaded_mod_paths, sub_dir, dep_fname);
    if downloaded {
        eprintln!("[cf_dep] 已下载前置: {}", dep_fname);
        dep_names.push(dep_fname.to_string());
    }
    if is_mod {
        installed.record_file_project("cf", &project_id, dep_fname);
    }

    if let Some(child_deps) = dep_file["dependencies"].as_array() {
        download_curseforge_required_dependencies(
            http,
            game_dir,
            name,
            mc_version,
            loader_type,
            loader,
            child_deps,
            visited,
            installed,
            dep_names,
            dep_errors,
            downloaded_mod_paths,
            depth + 1,
            cancel_name,
            transaction,
        )?;
    }

    Ok(())
}

fn next_online_stage_file_name() -> String {
    format!(
        ".oaoi-online-{}-{}.part",
        std::process::id(),
        ONLINE_MOD_STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn next_online_backup_path(path: &Path) -> Result<PathBuf, String> {
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "旧版 Mod 文件名无效".to_string())?;
    for index in 0..10_000u32 {
        let suffix = if index == 0 {
            ONLINE_MOD_BACKUP_SUFFIX.to_string()
        } else {
            format!(".{}{}", index, ONLINE_MOD_BACKUP_SUFFIX)
        };
        let candidate = path.with_file_name(format!("{}{}", file_name, suffix));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(format!("无法为旧版 Mod 创建备份名: {}", file_name))
}

fn mod_id_sets_overlap(left: &HashSet<String>, right: &HashSet<String>) -> bool {
    left.iter().any(|left_id| {
        let left_keys = dependency_identity_keys(left_id);
        right.iter().any(|right_id| {
            let right_keys = dependency_identity_keys(right_id);
            left_keys.iter().any(|key| right_keys.contains(key))
        })
    })
}

struct ReplacementProject<'a> {
    game_root: &'a Path,
    instance_name: &'a str,
    source: &'a str,
    project_id: &'a str,
}

#[derive(Clone, Debug)]
struct IdentifiedModConflict {
    path: PathBuf,
    snapshot: crate::mod_update::ModFileSnapshot,
}

fn conflicting_active_mod_paths(
    mods_dir: &Path,
    staged_path: &Path,
    final_path: &Path,
    loader: &str,
    mc_version: &str,
    project: Option<&ReplacementProject<'_>>,
) -> Result<(HashSet<String>, Vec<IdentifiedModConflict>), String> {
    let identities = crate::mod_analyzer::read_active_primary_mod_ids_for_replacement(
        mods_dir,
        staged_path,
        loader,
        mc_version,
    )?;
    let candidate_ids = identities.get(staged_path).map(|item| item.ids.clone()).unwrap_or_default();
    let project = project.filter(|project| !project.project_id.trim().is_empty());
    let replacement_projects = project
        .map(|project| {
            // 缓存只能证明当前 Loader 可加载的文件属于某个项目，并且必须核对内容哈希。
            let active_files = identities
                .keys()
                .filter_map(|path| path.file_name()?.to_str())
                .map(|name| format!("mods/{}", name))
                .collect::<HashSet<_>>();
            crate::mod_update::load_cached_mod_replacements_by_file(
                project.game_root,
                project.instance_name,
                &active_files,
                project.source,
                project.project_id.trim(),
            )
        })
        .unwrap_or_default();

    use crate::mod_update::CachedModReplacement::{OtherProject, SameProject};
    let mut conflicts = Vec::new();
    for (path, mut scanned) in identities {
        if same_destination(&path, staged_path) || candidate_ids.is_empty() {
            continue;
        }
        let replacement = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| replacement_projects.get(&format!("mods/{}", name)))
            .copied();
        // 同名不是身份。仅靠 Mod ID 时，新文件必须保留旧文件声明的所有顶层身份。
        if replacement != Some(OtherProject)
            && (replacement == Some(SameProject) || scanned.ids.is_subset(&candidate_ids))
        {
            let snapshot = crate::mod_update::mod_file_snapshot(&path, &mut scanned.file, None)?;
            conflicts.push(IdentifiedModConflict { path, snapshot });
        }
    }
    if !same_destination(final_path, staged_path) {
        match std::fs::symlink_metadata(final_path) {
            Ok(_)
                if !conflicts
                    .iter()
                    .any(|item| same_destination(&item.path, final_path)) =>
            {
                return Err(format!(
                    "同名文件属于其他项目或无法核实 Mod 身份，已保留原文件: {}",
                    final_path.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("检查同名 Mod 文件失败: {}", error)),
        }
    }
    deduplicate_existing_mod_paths(&mut conflicts);
    Ok((candidate_ids, conflicts))
}

fn deduplicate_existing_mod_paths(paths: &mut Vec<IdentifiedModConflict>) {
    paths.sort_by(|left, right| left.path.cmp(&right.path));
    let mut seen = HashSet::new();
    // 目录枚举与缓存可能用不同大小写指向同一文件，只能备份一次。
    paths.retain(|item| seen.insert(item.path.canonicalize().unwrap_or_else(|_| item.path.clone())));
}

fn replace_staged_mod(
    staged_path: &Path,
    final_path: &Path,
    conflicts: &[IdentifiedModConflict],
    cancel_name: Option<&str>,
    transaction: &mut ModDownloadTransaction,
) -> Result<(), String> {
    ensure_optional_cancel_not_requested(cancel_name)?;
    let new_sha1 = hash_online_file(staged_path, cancel_name)?;
    if transaction.expected_content_files.iter().any(|(path, expected)| {
        same_destination(path, staged_path) && !expected.eq_ignore_ascii_case(&new_sha1)
    }) {
        return Err("下载的候选 Mod 已被修改，请重新下载".to_string());
    }
    backup_conflicting_mods(
        conflicts,
        final_path,
        &new_sha1,
        false,
        cancel_name,
        transaction,
    )?;
    publish_online_file(staged_path, final_path, &new_sha1, cancel_name, transaction)?;
    Ok(())
}

fn publish_online_file(
    staged_path: &Path,
    final_path: &Path,
    sha1: &str,
    cancel_name: Option<&str>,
    transaction: &mut ModDownloadTransaction,
) -> Result<(), String> {
    ensure_optional_cancel_not_requested(cancel_name)?;
    if final_path.exists() {
        return Err("下载目标已被其他文件占用".to_string());
    }
    // 先备份旧文件并登记创建记录，再发布新文件，支持中断回滚。
    let identity = match transaction.prepare_creation(final_path, staged_path, sha1)? {
        Some(identity) => identity,
        None => crate::mod_update::required_regular_file_identity(staged_path)?,
    };
    ensure_optional_cancel_not_requested(cancel_name)?;
    transaction.ensure_bound_instance()?;
    crate::mod_update::move_content_to_vacant_path(staged_path, final_path).map_err(|e| {
        format!(
            "替换 Mod 文件失败 {} -> {}: {}",
            staged_path.display(),
            final_path.display(),
            e
        )
    })?;
    transaction.forget_expected_content(staged_path);
    transaction.record(final_path.to_path_buf());
    transaction.published_file_identities.insert(final_path.to_path_buf(), identity);
    transaction.expect_content_file(final_path, sha1);
    ensure_optional_cancel_not_requested(cancel_name)?;
    Ok(())
}

fn backup_conflicting_mods(
    conflicts: &[IdentifiedModConflict],
    new_path: &Path,
    new_sha1: &str,
    keep_new_on_recovery: bool,
    cancel_name: Option<&str>,
    transaction: &mut ModDownloadTransaction,
) -> Result<(), String> {
    let mut ordered = conflicts.to_vec();
    deduplicate_existing_mod_paths(&mut ordered);
    // 复用已校验目标时，即使调用方带入文件别名也不能把目标自身移走。
    if keep_new_on_recovery {
        ordered.retain(|item| !same_destination(&item.path, new_path));
    }
    ordered.sort_by_key(|item| !same_destination(&item.path, new_path));
    let cancel = cancel_name.and_then(crate::instance::install_cancel_flag);
    for item in &ordered {
        ensure_optional_cancel_not_requested(cancel_name)?;
        let old_path = &item.path;
        if transaction.was_created(old_path) {
            let owned = transaction.published_file_identities.iter()
                .find(|(path, _)| same_destination(path, old_path));
            if owned.is_some_and(|(_, identity)| *identity != item.snapshot.identity) {
                return Err(format!("事务创建的 Mod 已被替换: {}", old_path.display()));
            }
            crate::mod_update::remove_transaction_new_file(
                old_path, &item.snapshot.sha1, Some(&item.snapshot.identity),
            )?;
        } else {
            let backup = crate::mod_update::backup_identified_online_mod(
                old_path, &item.snapshot, cancel.as_deref(), || {
                    transaction.prepare_replacement(old_path, new_path, new_sha1, &item.snapshot)
                },
            )?;
            transaction.record_replacement(old_path.clone(), backup);
        }
        transaction.forget_expected_content(old_path);
    }
    ensure_optional_cancel_not_requested(cancel_name)?;
    Ok(())
}

fn download_mod_with_safe_replacement(
    game_dir: &str,
    name: &str,
    download_urls: &[String],
    file_name: &str,
    cancel_name: Option<&str>,
    expected_file: &ExpectedDownloadFile,
    loader: &str,
    mc_version: &str,
    source: &str,
    project_id: &str,
    version_id: &str,
    transaction: &mut ModDownloadTransaction,
) -> Result<(String, bool), String> {
    let game_root = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let safe_file_name = safe_path_name(file_name, "文件名")?;
    require_online_mod_archive_name(game_dir, &safe_name, &safe_file_name, loader, mc_version)?;
    let mods_dir = version_dir(&game_root, &safe_name).join("mods");
    transaction.ensure_content_dir(&mods_dir)?;
    let final_path = mods_dir.join(&safe_file_name);
    crate::downloader::fs::ensure_managed_path_safe(&final_path)?;
    let project = ReplacementProject {
        game_root: &game_root,
        instance_name: &safe_name,
        source,
        project_id,
    };
    let mut selected = SelectedModVersion::new(source, project_id, version_id, &final_path);
    // 项目身份明确时在下载前报错；缺少项目身份时等候选 JAR 元数据补齐后复查。
    transaction.check_selected_version(&selected)?;

    let reusable_sha1 = if expected_file.sha1.is_some() && final_path.exists() {
        let verified = validate_existing_download(
            &final_path, &safe_file_name, expected_file, cancel_name,
        );
        ensure_optional_cancel_not_requested(cancel_name)?;
        verified.ok()
    } else {
        None
    };
    if let Some(new_sha1) = reusable_sha1 {
        require_legacy_mod_contents(&final_path, &safe_file_name)?;
        {
            let (candidate_ids, conflicts) = conflicting_active_mod_paths(
                &mods_dir,
                &final_path,
                &final_path,
                loader,
                mc_version,
                Some(&project),
            )?;
            selected.mod_ids = candidate_ids;
            transaction.check_selected_version(&selected)?;
            ensure_optional_cancel_not_requested(cancel_name)?;
            backup_conflicting_mods(
                &conflicts,
                &final_path,
                &new_sha1,
                true,
                cancel_name,
                transaction,
            )?;
        }
        ensure_optional_cancel_not_requested(cancel_name)?;
        transaction.expect_content_file(&final_path, &new_sha1);
        transaction.record_installed_mod_source(
            &final_path,
            source,
            project_id,
            version_id,
            download_urls,
            expected_file,
            cancel_name,
        )?;
        transaction.record_selected_version(selected);
        return Ok((format!("已存在且校验通过: {}", safe_file_name), false));
    }

    let stage_file_name = next_online_stage_file_name();
    download_to_dir_with_candidates(
        game_dir,
        name,
        download_urls,
        &stage_file_name,
        "mods",
        cancel_name,
        expected_file,
        transaction,
    )?;
    let staged_path = mods_dir.join(&stage_file_name);
    ensure_optional_cancel_not_requested(cancel_name)?;
    require_legacy_mod_contents(&staged_path, &safe_file_name)?;
    let (candidate_ids, conflicts) = conflicting_active_mod_paths(
        &mods_dir,
        &staged_path,
        &final_path,
        loader,
        mc_version,
        Some(&project),
    )
    .map_err(|e| format!("检查 Mod 替换条件失败 {}: {}", safe_file_name, e))?;
    selected.mod_ids = candidate_ids;
    transaction.check_selected_version(&selected)?;
    ensure_optional_cancel_not_requested(cancel_name)?;
    replace_staged_mod(
        &staged_path,
        &final_path,
        &conflicts,
        cancel_name,
        transaction,
    )?;
    transaction.record_installed_mod_source(
        &final_path,
        source,
        project_id,
        version_id,
        download_urls,
        expected_file,
        cancel_name,
    )?;
    transaction.record_selected_version(selected);

    if conflicts.is_empty() {
        Ok((safe_file_name, true))
    } else {
        eprintln!(
            "[mod-download] 已安全替换 {} 个同项目或同 Mod ID 旧文件: {}",
            conflicts.len(),
            safe_file_name
        );
        Ok((format!("{} (已替换旧版)", safe_file_name), true))
    }
}

fn push_downloaded_mod_path(paths: &mut Vec<String>, sub_dir: &str, file_name: &str) {
    if sub_dir != "mods" {
        return;
    }
    let Ok(safe_file_name) = safe_path_name(file_name, "文件名") else {
        return;
    };
    if !crate::mod_analyzer::is_mod_archive_name(&safe_file_name, true) {
        return;
    }
    let rel_path = format!("mods/{}", safe_file_name);
    if !paths.iter().any(|item| item == &rel_path) {
        paths.push(rel_path);
    }
}

fn do_download_to_dir(
    _http: &reqwest::blocking::Client,
    game_dir: &str,
    name: &str,
    download_url: &str,
    file_name: &str,
    sub_dir: &str,
    cancel_name: Option<&str>,
    expected_file: &ExpectedDownloadFile,
    transaction: &mut ModDownloadTransaction,
) -> Result<String, String> {
    download_to_dir_with_candidates(
        game_dir,
        name,
        &[download_url.to_string()],
        file_name,
        sub_dir,
        cancel_name,
        expected_file,
        transaction,
    )
}

fn download_to_dir_with_candidates(
    game_dir: &str,
    name: &str,
    download_urls: &[String],
    file_name: &str,
    sub_dir: &str,
    cancel_name: Option<&str>,
    expected_file: &ExpectedDownloadFile,
    transaction: &mut ModDownloadTransaction,
) -> Result<String, String> {
    if is_cancelled(cancel_name) {
        return Err("用户取消下载".to_string());
    }
    let dir = resolve_game_dir(game_dir);
    let safe_name = safe_path_name(name, "版本名")?;
    let safe_file_name = safe_path_name(file_name, "文件名")?;
    let safe_sub_dir = match sub_dir {
        "mods" => "mods",
        "resourcepacks" => "resourcepacks",
        "shaderpacks" => "shaderpacks",
        _ => return Err(format!("非法下载目录: {}", sub_dir)),
    };
    let target_dir = version_dir(&dir, &safe_name).join(safe_sub_dir);
    transaction.ensure_content_dir(&target_dir)?;
    let dest = target_dir.join(&safe_file_name);

    if dest.exists() {
        if expected_file.sha1.is_none() {
            return Err(format!(
                "同名文件冲突 {}: 下载源缺少可比对的 SHA-1，已保留现有文件",
                safe_file_name
            ));
        }
        let sha1 = validate_existing_download(&dest, &safe_file_name, expected_file, cancel_name)?;
        transaction.expect_content_file(&dest, &sha1);
        return Ok(format!("已存在且校验通过: {}", safe_file_name));
    }
    if is_cancelled(cancel_name) {
        return Err("用户取消下载".to_string());
    }

    let candidate_urls = if expected_file.sha1.is_some() {
        download_urls.to_vec()
    } else {
        crate::modpack::download_mirror::ordered_mod_download_urls(download_urls.iter().cloned(), false, false)
    };
    let candidates = candidate_urls
        .iter()
        .map(|url| url.trim())
        .filter(|url| !url.is_empty())
        .map(DownloadCandidate::new)
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Err("没有可用下载地址".to_string());
    }

    let mut options = DownloadEngineOptions::default();
    options.max_global_connections = DownloadEngineOptions::default_global_connection_limit();
    options.max_active_files = 1;
    options.max_connections_per_file = 16;
    let pool = crate::instance::install_download_pool(
        cancel_name.unwrap_or(&safe_file_name),
        options.max_global_connections,
    );
    let manager = DownloadManager::with_options_and_pool(options, pool)?;
    let _manager_registration =
        cancel_name.map(|task_key| crate::instance::register_download_manager(task_key, &manager));
    let request_id = format!(
        "online-resource:{}:{}:{}",
        safe_name, safe_sub_dir, safe_file_name
    );
    // 未知摘要的下载先落入私有暂存，校验并记录事务后再发布。
    let download_path = target_dir.join(next_online_stage_file_name());
    transaction.temporary_files.push(download_path.clone());
    // 随机私有暂存无法续传，取消时一并清理。
    let mut request = DownloadRequest::new(request_id, candidates, &download_path)
        .with_max_size(MAX_MODPACK_ENTRY_SIZE)
        .without_resume();
    if let Some(size) = expected_file.size {
        request = request.with_expected_size(size);
    }
    if let Some(sha1) = expected_file.sha1.as_deref() {
        request = request.with_expected_sha1(sha1.to_string());
    } else {
        request = request.with_platform_cdn_only();
    }

    if let Err(error) = manager.download_one(request, |_| {}) {
        if is_cancelled(cancel_name) {
            return Err("用户取消下载".to_string());
        }
        return Err(format!("下载失败: {}", error));
    }
    let sha1 = validate_new_download(&download_path, &safe_file_name, expected_file, cancel_name)?;
    publish_online_file(&download_path, &dest, &sha1, cancel_name, transaction)?;

    Ok(safe_file_name)
}

pub fn online_mod_cancel_name(name: &str, project_id: &str, version_id: Option<&str>) -> String {
    format!(
        "online-mod:{}:{}:{}",
        name,
        project_id,
        version_id.unwrap_or("")
    )
}

pub fn online_mod_cancel_key(
    game_dir: &str,
    name: &str,
    project_id: &str,
    version_id: Option<&str>,
) -> String {
    crate::instance::scoped_task_key(
        game_dir,
        &online_mod_cancel_name(name, project_id, version_id),
    )
}

fn is_cancelled(cancel_name: Option<&str>) -> bool {
    cancel_name.is_some_and(crate::instance::is_cancelled)
}

fn hash_online_file(path: &Path, cancel_name: Option<&str>) -> Result<String, String> {
    match cancel_name.and_then(crate::instance::install_cancel_flag) {
        Some(flag) => crate::downloader::fs::hash_file_sha1_with_cancel(path, &flag),
        None => crate::downloader::fs::hash_file_sha1(path),
    }
}

fn ensure_not_cancelled(cancel_name: &str) -> Result<(), String> {
    if crate::instance::is_cancelled(cancel_name) {
        Err("用户取消下载".to_string())
    } else {
        Ok(())
    }
}

fn wait_for_online_mod_lock<'a>(
    lock: &'a crate::transaction_lock::TransactionLock,
    cancel_name: &str,
) -> Result<crate::transaction_lock::TransactionGuard<'a>, String> {
    loop {
        ensure_not_cancelled(cancel_name)?;
        match lock.try_lock() {
            Ok(guard) => {
                ensure_not_cancelled(cancel_name)?;
                return Ok(guard);
            }
            Err(crate::transaction_lock::LockError::Busy) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(crate::transaction_lock::LockError::Failed(message)) => return Err(message),
        }
    }
}

fn ensure_optional_cancel_not_requested(cancel_name: Option<&str>) -> Result<(), String> {
    if is_cancelled(cancel_name) {
        Err("用户取消下载".to_string())
    } else {
        Ok(())
    }
}

#[cfg(test)]
fn finish_mod_download<T>(
    result: Result<T, String>,
    transaction: &mut ModDownloadTransaction,
    cancel_name: &str,
) -> Result<T, String> {
    finish_mod_download_with_progress(result, transaction, cancel_name, || {})
        .map_err(|error| error.message)
}

fn finish_verified_online_mod_download(
    result: Result<String, String>,
    transaction: &mut ModDownloadTransaction,
    cancel_name: &str,
    on_commit: &dyn Fn(),
    runtime: &OnlineModRuntime<'_>,
) -> Result<String, OnlineModDownloadError> {
    let mut configs = Vec::new();
    let mut unchanged_files = Vec::new();
    let result = result.and_then(|value| {
        ensure_not_cancelled(cancel_name)?;
        // 再次核对下载前的完整继承链，并固定配置到依赖校验和文件提交结束。
        configs = crate::fabric_upgrade::lock_current_version_sources(runtime.sources)?;
        unchanged_files = transaction.validate_dependencies(runtime.loader, runtime.mc_version, runtime.java)?;
        Ok(value)
    });
    let result = finish_mod_download_with_progress(result, transaction, cancel_name, on_commit);
    drop((configs, unchanged_files));
    result
}

fn finish_mod_download_with_progress<T>(
    result: Result<T, String>,
    transaction: &mut ModDownloadTransaction,
    cancel_name: &str,
    on_commit: impl FnOnce(),
) -> Result<T, OnlineModDownloadError> {
    let result = result.and_then(|value| {
        ensure_not_cancelled(cancel_name)?;
        transaction.commit_with_progress(Some(cancel_name), on_commit)?;
        Ok(value)
    });
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            let cancelled = is_cancelled(Some(cancel_name)) || error == "用户取消下载";
            match transaction.rollback() {
                Ok(()) if cancelled => Err("用户取消下载".into()),
                Ok(()) => Err(error.into()),
                Err(rollback_error) => Err(OnlineModDownloadError {
                    kind: OnlineModDownloadErrorKind::RollbackFailed,
                    message: format!("{error}；自动回滚失败: {rollback_error}"),
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        conflicting_active_mod_paths, curseforge_file_matches_instance, finish_mod_download,
        installed_mod_satisfies_modrinth_dependency, modrinth_dependency_ids,
        modrinth_dependency_version_url, modrinth_version_matches_game,
        modrinth_version_matches_loader, online_mod_cancel_key, replace_staged_mod,
        validate_existing_download, validate_new_download, ExpectedDownloadFile,
        InstalledDependencyIndex, ModDownloadTransaction, OnlineModCancelGuard,
    };
    use std::io::Write;

    #[test]
    fn legacy_neoforge_平台筛选仅放行1201的forge文件() {
        let version = serde_json::json!({"id":"legacy", "version_number":"1", "loaders":["forge"], "game_versions":["1.20.1"], "files":[{"filename":"legacy.jar"}]});
        assert!(modrinth_version_matches_loader(
            &version, "neoforge", "mod", "1.20.1"
        ));
        assert!(!modrinth_version_matches_loader(
            &version, "neoforge", "mod", "1.20.2"
        ));
        assert_eq!(
            super::parse_modrinth_versions(
                &serde_json::json!([version]),
                "neoforge",
                "mod",
                "1.20.1"
            )
            .unwrap()
            .len(),
            1
        );
        let future = serde_json::json!({"loaders":["forge"], "game_versions":["1.21.1"]});
        assert!(!modrinth_version_matches_loader(
            &future, "neoforge", "mod", "1.20.1"
        ));
        assert!(!super::mod_loader_is_compatible(
            "forge", "neoforge", "1.20.1"
        ));
        let cf = serde_json::json!({"gameVersions":["1.20.1", "Forge"]});
        assert!(curseforge_file_matches_instance(
            &cf, "1.20.1", "neoforge", "mod"
        ));
        assert!(!curseforge_file_matches_instance(
            &cf, "1.20.2", "neoforge", "mod"
        ));
        assert!(
            !super::curseforge_versions_url("42", "neoforge", "mod", "1.20.1", 0)
                .contains("modLoaderType")
        );
        assert!(
            super::curseforge_versions_url("42", "neoforge", "mod", "1.20.2", 0)
                .contains("modLoaderType=6")
        );
        let dependency_url = modrinth_dependency_version_url(
            &serde_json::json!({"project_id":"legacy"}),
            Some("legacy"),
            "1.20.1",
            "neoforge",
            super::DependencyProjectType::Mod,
        )
        .unwrap();
        assert!(dependency_url.contains("[\"neoforge\",\"forge\"]"));
    }

    #[test]
    fn quilt_只单向接受_fabric_且版本列表保留真实平台标签() {
        for (instance, file, allowed) in [
            ("quilt", "fabric", true),
            ("Quilt", "Fabric", true),
            ("quilt", "quilt", true),
            ("quilt", "forge", false),
            ("quilt", "neoforge", false),
            ("fabric", "quilt", false),
            ("forge", "fabric", false),
            ("forge", "forge", true),
        ] {
            let version = serde_json::json!({
                "id":"N5XeV21r", "version_number":"2.5.1", "loaders":[file],
                "game_versions":["1.20.1"], "files":[{"filename":"appleskin.jar"}]
            });
            assert_eq!(
                modrinth_version_matches_loader(&version, instance, "mod", "1.20.1"),
                allowed
            );
            let listed = super::parse_modrinth_versions(
                &serde_json::json!([version]),
                instance,
                "mod",
                "1.20.1",
            )
            .unwrap();
            assert_eq!(listed.len(), usize::from(allowed));
            if allowed {
                assert_eq!(listed[0].loaders, file);
            }
            let cf = serde_json::json!({"gameVersions":["1.20.1",file]});
            assert_eq!(
                curseforge_file_matches_instance(&cf, "1.20.1", instance, "mod"),
                allowed
            );
            assert!(!curseforge_file_matches_instance(
                &cf, "1.21.1", instance, "mod"
            ));
        }
    }

    #[test]
    fn quilt_mr_前置查询包含_fabric_但不放行其他平台或游戏版本() {
        let mut urls = Vec::new();
        let (version, _) = super::resolve_modrinth_dependency_with_fetch(
            &serde_json::json!({"project_id":"api"}),
            Some("api"),
            "1.20.1",
            "quilt",
            |url| {
                urls.push(url.to_string());
                if url.ends_with("/project/api") {
                    Ok(serde_json::json!({"id":"api","project_type":"mod"}))
                } else {
                    Ok(serde_json::json!([
                        {"id":"forge","project_id":"api","loaders":["forge"],"game_versions":["1.20.1"]},
                        {"id":"wrong-game","project_id":"api","loaders":["fabric"],"game_versions":["1.21.1"]},
                        {"id":"api-fabric","project_id":"api","loaders":["fabric"],"game_versions":["1.20.1"]}
                    ]))
                }
            },
        )
        .unwrap();
        assert_eq!(version["id"], "api-fabric");
        let query: std::collections::HashMap<_, _> = reqwest::Url::parse(&urls[1])
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&query["loaders"]).unwrap(),
            serde_json::json!(["quilt", "fabric"])
        );
        assert_eq!(query["game_versions"], "[\"1.20.1\"]");
    }

    #[test]
    fn quilt_cf_主文件和前置跨页寻找_fabric_并传递后页失败() {
        for dependency in [false, true] {
            let mut file_requests = 0;
            let mut fetch = |url: &str| {
                if url.ends_with("/mods/42") {
                    return Ok(serde_json::json!({"data":{"id":42,"classId":6}}));
                }
                let query: std::collections::HashMap<_, _> = reqwest::Url::parse(url)
                    .unwrap()
                    .query_pairs()
                    .into_owned()
                    .collect();
                assert_eq!(query["gameVersion"], "1.20.1");
                assert!(!query.contains_key("modLoaderType"));
                file_requests += 1;
                match query["index"].as_str() {
                    "0" => Ok(serde_json::json!({
                        "data":vec![serde_json::json!({"id":1,"modId":42,"gameVersions":["1.20.1","Forge"]});50],
                        "pagination":{"index":0,"totalCount":52}
                    })),
                    "50" => Ok(serde_json::json!({
                        "data":[
                            {"id":2,"modId":42,"gameVersions":["1.21.1","Fabric"]},
                            {"id":3,"modId":42,"gameVersions":["1.20.1","Fabric"]}
                        ], "pagination":{"index":50,"totalCount":52}
                    })),
                    _ => panic!("未预期的分页: {url}"),
                }
            };
            let file = if dependency {
                super::resolve_curseforge_dependency_with_fetch(42, "1.20.1", "quilt", &mut fetch)
                    .unwrap()
                    .0
            } else {
                super::resolve_curseforge_compatible_file_with_fetch(
                    "42", "1.20.1", "quilt", "mod", &mut fetch,
                )
                .unwrap()
            };
            assert_eq!(file["id"], 3);
            assert_eq!(file_requests, 2);
        }
        let error = super::resolve_curseforge_compatible_file_with_fetch(
            "42",
            "1.20.1",
            "quilt",
            "mod",
            |url| {
                if url.contains("index=0") {
                    Ok(
                        serde_json::json!({"data":[{"gameVersions":["1.20.1","Forge"]}],
                        "pagination":{"index":0,"totalCount":2}}),
                    )
                } else {
                    Err("第二页网络失败".to_string())
                }
            },
        )
        .unwrap_err();
        assert_eq!(error, "第二页网络失败");
    }

    #[test]
    fn quilt_经_mr_和_cf_下载_fabric_文件后可提交真实安装事务() {
        for source in ["mr", "cf"] {
            let fixture = DependencyFixture::new();
            let jar_path = fixture.root.join("source.jar");
            write_fabric_mod_jar(&jar_path, "appleskin", "2.5.1");
            let jar = std::fs::read(&jar_path).unwrap();
            let digest = sha1_smol::Sha1::from(&jar).digest().to_string();
            let server = DependencyFileServer::new(jar.clone(), Vec::new());
            let url = format!("{}/appleskin.jar", server.address);
            let mut installed = InstalledDependencyIndex::load(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
                "quilt",
            );
            let mut transaction = ModDownloadTransaction::for_instance(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            );
            let mut errors = Vec::new();
            let http = reqwest::blocking::Client::new();
            let result = if source == "mr" {
                super::download_modrinth_dependency_version(
                    &http,
                    fixture.root.to_str().unwrap(),
                    "instance",
                    "1.20.1",
                    "quilt",
                    Some("EsAfCjCV"),
                    Some("N5XeV21r"),
                    serde_json::json!({
                        "id":"N5XeV21r","project_id":"EsAfCjCV","game_versions":["1.20.1"],
                        "loaders":["fabric"],"files":[{"filename":"appleskin.jar","url":url,"size":jar.len(),
                           "hashes":{"sha1":digest}}]
                    }),
                    super::DependencyProjectType::Mod,
                    &fixture.mods_dir,
                    &mut Default::default(),
                    &mut installed,
                    &mut Vec::new(),
                    &mut errors,
                    &mut Vec::new(),
                    0,
                    "",
                    &mut transaction,
                )
            } else {
                super::download_curseforge_dependency_file(
                    &http,
                    fixture.root.to_str().unwrap(),
                    "instance",
                    "1.20.1",
                    "5",
                    "quilt",
                    42,
                    serde_json::json!({"id":43,"fileName":"appleskin.jar","downloadUrl":url,
                        "fileLength":jar.len(),"gameVersions":["1.20.1","Fabric"],
                        "hashes":[{"algo":1,"value":digest}]}),
                    super::DependencyProjectType::Mod,
                    &fixture.mods_dir,
                    &mut Default::default(),
                    &mut installed,
                    &mut Vec::new(),
                    &mut errors,
                    &mut Vec::new(),
                    0,
                    "",
                    &mut transaction,
                )
            };
            assert!(result.is_ok(), "{source}: {result:?}");
            assert!(errors.is_empty(), "{source}: {errors:?}");
            let validation = transaction.validate_dependencies("quilt", "1.20.1", &Default::default());
            finish_mod_download(validation, &mut transaction, "").unwrap();
            assert_eq!(
                std::fs::read(fixture.mods_dir.join("appleskin.jar")).unwrap(),
                jar
            );
            assert!(installed.has_mod_aliases(&["appleskin".to_string()]));
        }
    }

    fn identify_for_test(path: &std::path::Path) -> super::IdentifiedModConflict {
        let mut file = crate::downloader::fs::open_stable_read(path).unwrap();
        let snapshot = crate::mod_update::mod_file_snapshot(path, &mut file, None).unwrap();
        super::IdentifiedModConflict { path: path.to_path_buf(), snapshot }
    }

    fn test_conflict_paths(files: &[super::IdentifiedModConflict]) -> Vec<std::path::PathBuf> {
        files.iter().map(|file| file.path.clone()).collect()
    }

    fn test_file(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "oaoi-{}-{}-{}",
            name,
            std::process::id(),
            super::MOD_DOWNLOAD_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    fn write_fabric_mod_jar(path: &std::path::Path, mod_id: &str, version: &str) {
        let file = std::fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(
                serde_json::json!({
                    "schemaVersion": 1,
                    "id": mod_id,
                    "version": version,
                    "name": mod_id
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        writer.finish().unwrap();
    }

    fn write_fabric_mod_with_embedded_jars(
        path: &std::path::Path,
        mod_id: &str,
        embedded_count: usize,
    ) {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let mut jars = Vec::new();
        for index in 0..embedded_count {
            let name = format!("META-INF/jars/{index}.jar");
            let mut nested = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            nested
                .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
                .unwrap();
            let descriptor = serde_json::json!({
                "schemaVersion": 1,
                "id": format!("{mod_id}_nested_{index}"),
                "version": "1.0.0"
            });
            nested
                .write_all(serde_json::to_string(&descriptor).unwrap().as_bytes())
                .unwrap();
            let bytes = nested.finish().unwrap().into_inner();
            writer
                .start_file(&name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(&bytes).unwrap();
            jars.push(serde_json::json!({"file": name}));
        }
        writer
            .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        let descriptor = serde_json::json!({
            "schemaVersion": 1, "id": mod_id, "version": "1.0.0", "jars": jars
        });
        writer
            .write_all(serde_json::to_string(&descriptor).unwrap().as_bytes())
            .unwrap();
        writer.finish().unwrap();
    }

    fn write_primary_descriptor_jar(path: &std::path::Path, descriptors: &[(&str, &str)]) {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, text) in descriptors {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(text.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn 在线新建主模组和新前置随旧前置升级一起恢复() {
        let fixture = DependencyFixture::new();
        let api = fixture.write_mod("api.jar", "api", "1.0.0");
        let original = std::fs::read(&api).unwrap();
        let mut transaction =
            ModDownloadTransaction::for_instance(&fixture.game_root, "instance", &fixture.mods_dir);
        let main_stage = fixture.mods_dir.join("main.part");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&main_stage).unwrap());
        writer
            .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(
                serde_json::json!({
                    "schemaVersion":1, "id":"main", "version":"1.0.0",
                    "depends":{"api":">=2", "new_api":">=1"}
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        writer.finish().unwrap();
        let main = fixture.mods_dir.join("main.jar");
        replace_staged_mod(&main_stage, &main, &[], None, &mut transaction).unwrap();
        let new_api_stage = fixture.write_mod("new-api.part", "new_api", "1.0.0");
        let new_api = fixture.mods_dir.join("new-api.jar");
        replace_staged_mod(&new_api_stage, &new_api, &[], None, &mut transaction).unwrap();
        let api_stage = fixture.write_mod("api.part", "api", "2.0.0");
        replace_staged_mod(
            &api_stage,
            &api,
            &[identify_for_test(&api)],
            None,
            &mut transaction,
        )
        .unwrap();
        transaction
            .validate_dependencies("fabric", "1.21.1", &Default::default())
            .unwrap();

        // 丢弃全部内存记录，只用磁盘日志模拟进程中断后的恢复。
        transaction.finished = true;
        drop(transaction);
        assert!(
            crate::mod_update::recover_uncommitted_mod_update_transaction(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            )
            .unwrap()
        );
        assert!(!main.exists() && !new_api.exists());
        assert_eq!(std::fs::read(&api).unwrap(), original);
        assert!(
            !crate::mod_update::recover_uncommitted_mod_update_transaction(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            )
            .unwrap()
        );
    }

    #[test]
    fn 在线纯新增提交保留文件取消恢复文件() {
        for commit in [true, false] {
            let fixture = DependencyFixture::new();
            let mut transaction = ModDownloadTransaction::for_instance(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            );
            let staged = fixture.write_mod("new.part", "main", "1.0.0");
            let target = fixture.mods_dir.join("main.jar");
            replace_staged_mod(&staged, &target, &[], None, &mut transaction).unwrap();
            assert!(transaction.persistent_transaction_id.is_some());
            if commit {
                finish_mod_download(Ok(()), &mut transaction, "").unwrap();
            } else {
                let error = finish_mod_download::<()>(
                    Err("用户取消下载".to_string()),
                    &mut transaction,
                    "",
                )
                .unwrap_err();
                assert_eq!(error, "用户取消下载");
            }
            assert_eq!(target.exists(), commit);
            assert!(
                !crate::mod_update::recover_uncommitted_mod_update_transaction(
                    &fixture.game_root,
                    "instance",
                    &fixture.mods_dir,
                )
                .unwrap()
            );
        }
    }

    #[test]
    fn 在线同名连续发布后中断恢复最初版本() {
        for stop_before_publication in [true, false] {
            let fixture = DependencyFixture::new();
            let target = fixture.write_mod("api.jar", "api", "1.0.0");
            let original = std::fs::read(&target).unwrap();
            let mut transaction = ModDownloadTransaction::for_instance(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            );
            let second = fixture.write_mod("second.part", "api", "2.0.0");
            replace_staged_mod(
                &second,
                &target,
                &[identify_for_test(&target)],
                None,
                &mut transaction,
            )
            .unwrap();
            let third = fixture.write_mod("third.part", "api", "3.0.0");
            if stop_before_publication {
                let hash = crate::downloader::fs::hash_file_sha1(&third).unwrap();
                super::backup_conflicting_mods(
                    &[identify_for_test(&target)],
                    &target,
                    &hash,
                    false,
                    None,
                    &mut transaction,
                )
                .unwrap();
                transaction.prepare_creation(&target, &third, &hash).unwrap();
                std::fs::remove_file(third).unwrap();
            } else {
                replace_staged_mod(
                    &third,
                    &target,
                    &[identify_for_test(&target)],
                    None,
                    &mut transaction,
                )
                .unwrap();
            }
            transaction.finished = true;
            drop(transaction);
            assert!(
                crate::mod_update::recover_uncommitted_mod_update_transaction(
                    &fixture.game_root,
                    "instance",
                    &fixture.mods_dir,
                )
                .unwrap()
            );
            assert_eq!(std::fs::read(target).unwrap(), original);
        }
    }

    #[test]
    fn 在线回滚不删除外部修改且恢复进度可以重试() {
        let fixture = DependencyFixture::new();
        let api = fixture.write_mod("api.jar", "api", "1.0.0");
        let original_api = std::fs::read(&api).unwrap();
        let mut transaction =
            ModDownloadTransaction::for_instance(&fixture.game_root, "instance", &fixture.mods_dir);
        let main_stage = fixture.write_mod("main.part", "main", "1.0.0");
        let main = fixture.mods_dir.join("main.jar");
        replace_staged_mod(&main_stage, &main, &[], None, &mut transaction).unwrap();
        let main_bytes = std::fs::read(&main).unwrap();
        let api_stage = fixture.write_mod("api.part", "api", "2.0.0");
        replace_staged_mod(
            &api_stage,
            &api,
            &[identify_for_test(&api)],
            None,
            &mut transaction,
        )
        .unwrap();
        std::fs::write(&main, b"external change").unwrap();

        let error = transaction.rollback().unwrap_err();
        assert!(error.contains("内容已变化"));
        assert_eq!(std::fs::read(&main).unwrap(), b"external change");
        assert!(!api.exists());
        let repeated = crate::mod_update::recover_uncommitted_mod_update_transaction(
            &fixture.game_root,
            "instance",
            &fixture.mods_dir,
        )
        .unwrap_err();
        assert!(repeated.contains("内容已变化"));
        std::fs::write(&main, main_bytes).unwrap();
        assert!(
            crate::mod_update::recover_uncommitted_mod_update_transaction(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            )
            .unwrap()
        );
        assert!(!main.exists());
        assert_eq!(std::fs::read(api).unwrap(), original_api);
    }

    #[test]
    fn 在线资源和光影发布也写持久创建记录且保留原有文件() {
        let fixture = DependencyFixture::new();
        let mut transaction =
            ModDownloadTransaction::for_instance(&fixture.game_root, "instance", &fixture.mods_dir);
        let instance_dir = crate::instance::version_dir(&fixture.game_root, "instance");
        for sub_dir in ["mods", "resourcepacks", "shaderpacks"] {
            let dir = instance_dir.join(sub_dir);
            std::fs::create_dir_all(&dir).unwrap();
            let existing = dir.join("existing.zip");
            std::fs::write(&existing, b"existing bytes").unwrap();
            let staged = dir.join("new.part");
            std::fs::write(&staged, b"new bytes").unwrap();
            let hash = crate::downloader::fs::hash_file_sha1(&staged).unwrap();
            assert!(
                super::publish_online_file(&staged, &existing, &hash, None, &mut transaction)
                    .is_err()
            );
            super::publish_online_file(
                &staged,
                &dir.join("new.zip"),
                &hash,
                None,
                &mut transaction,
            )
            .unwrap();
        }
        transaction.finished = true;
        drop(transaction);
        crate::mod_update::recover_uncommitted_mod_update_transaction(
            &fixture.game_root,
            "instance",
            &fixture.mods_dir,
        )
        .unwrap();
        for sub_dir in ["mods", "resourcepacks", "shaderpacks"] {
            let dir = instance_dir.join(sub_dir);
            assert_eq!(
                std::fs::read(dir.join("existing.zip")).unwrap(),
                b"existing bytes"
            );
            assert!(!dir.join("new.zip").exists());
        }
    }

    #[test]
    fn 资源缺少或复用内容变化时不能提交安装() {
        let fixture = DependencyFixture::new();
        let instance = fixture.mods_dir.parent().unwrap();
        let resources = instance.join("resourcepacks");
        std::fs::create_dir(&resources).unwrap();
        let reused = resources.join("reused.zip");
        let staged = resources.join("staged.part");
        let created = resources.join("new.zip");
        let content = b"resource contents";
        let sha1 = sha1_smol::Sha1::from(content).digest().to_string();
        std::fs::write(&reused, content).unwrap();
        std::fs::write(&staged, content).unwrap();
        let mut transaction =
            ModDownloadTransaction::for_instance(&fixture.game_root, "instance", &fixture.mods_dir);
        super::download_to_dir_with_candidates(
            fixture.game_root.to_str().unwrap(), "instance", &[], "reused.zip",
            "resourcepacks", None, &ExpectedDownloadFile { size: None, sha1: Some(sha1.clone()) },
            &mut transaction,
        ).unwrap();
        super::publish_online_file(&staged, &created, &sha1, None, &mut transaction).unwrap();

        std::fs::write(&reused, b"user resource").unwrap();
        assert!(transaction.commit().unwrap_err().contains("内容已变化"));
        std::fs::write(&reused, content).unwrap();
        std::fs::remove_file(&created).unwrap();
        assert!(transaction.commit().unwrap_err().contains("new.zip"));
        transaction.rollback().unwrap();
        assert_eq!(std::fs::read(reused).unwrap(), content);
    }

    #[test]
    fn 前置项目类型决定_mr_查询且仅版本_id_也能解析类型() {
        use super::DependencyProjectType::{Mod, ResourcePack, Shader};
        for (kind, project_type, loaders) in [
            (Mod, "mod", vec!["fabric"]),
            (ResourcePack, "resourcepack", vec!["minecraft"]),
            (Shader, "shader", vec!["iris"]),
        ] {
            for exact in [false, true] {
                let dependency = if exact {
                    serde_json::json!({"version_id":"v1"})
                } else {
                    serde_json::json!({"project_id":"project"})
                };
                let mut urls = Vec::new();
                let version = serde_json::json!({
                    "id":"v1","project_id":"project","game_versions":["1.21.1"],"loaders":loaders
                });
                let (resolved, project) = super::resolve_modrinth_dependency_with_fetch(
                    &dependency, if exact { None } else { Some("project") }, "1.21.1", "fabric",
                    |url| {
                        urls.push(url.to_string());
                        if url.ends_with("/project/project") {
                            Ok(serde_json::json!({"project_type":project_type,"id":"project","slug":"alias"}))
                        } else if url.contains("/project/project/version?") {
                            Ok(serde_json::json!([{"game_versions":["1.20.1"],"loaders":["forge"]},version]))
                        } else if url.ends_with("/version/v1") {
                            Ok(version.clone())
                        } else {
                            Err(format!("未预期的测试请求: {}", url))
                        }
                    },
                ).unwrap();
                assert_eq!(project, kind);
                assert_eq!(resolved["id"], "v1");
                if exact {
                    assert_eq!(urls.len(), 2);
                    assert!(urls[0].ends_with("/version/v1"));
                    assert!(urls[1].ends_with("/project/project"));
                } else {
                    assert!(urls[0].ends_with("/project/project"));
                    assert!(urls[1].contains("game_versions=[\"1.21.1\"]"));
                    assert_eq!(urls[1].contains("loaders="), kind == Mod);
                }
            }
        }
    }

    #[test]
    fn 前置项目类型决定_cf_查询并保留游戏版本筛选() {
        use super::DependencyProjectType::{Mod, ResourcePack, Shader};
        for (class_id, kind) in [(6, Mod), (12, ResourcePack), (6552, Shader)] {
            let mut urls = Vec::new();
            let (file, project_type) = super::resolve_curseforge_dependency_with_fetch(
                42, "1.21.1", "fabric", |url| {
                    urls.push(url.to_string());
                    if url.ends_with("/mods/42") {
                        Ok(serde_json::json!({"data":{"id":42,"classId":class_id}}))
                    } else {
                        Ok(serde_json::json!({"data":[
                            {"id":1,"modId":42,"gameVersions":["1.20.1","Forge"]},
                            {"id":2,"modId":42,"gameVersions":if kind == Mod { vec!["1.21.1","Fabric"] } else { vec!["1.21.1"] }}
                        ]}))
                    }
                },
            ).unwrap();
            assert_eq!(project_type, kind);
            assert_eq!(file["id"], 2);
            assert!(urls[0].ends_with("/mods/42"));
            assert!(urls[1].contains("gameVersion=1.21.1"));
            assert_eq!(urls[1].contains("modLoaderType=4"), kind == Mod);
        }
    }

    #[test]
    fn modrinth精确前置检查版本和项目均对应声明() {
        let dependency = serde_json::json!({"project_id":"OwnerAbc","version_id":"v1"});
        for (version, error_fragment) in [
            (
                serde_json::json!({"id":"v2","project_id":"OwnerAbc"}),
                "版本响应与请求不匹配",
            ),
            (
                serde_json::json!({"id":"v1","project_id":"ownerabc"}),
                "不属于声明的项目",
            ),
        ] {
            let mut lookups = 0;
            let result = super::resolve_modrinth_dependency_with_fetch(
                &dependency,
                Some("OwnerAbc"),
                "1.21.1",
                "fabric",
                |_| {
                    lookups += 1;
                    Ok(version.clone())
                },
            );
            assert!(matches!(result, Err(error) if error.contains(error_fragment)));
            assert_eq!(lookups, 1);
        }
    }

    #[test]
    fn 未知前置项目类型和缺失项目_id_不会回落到_mod() {
        for project in [
            serde_json::json!({}),
            serde_json::json!({"project_type":"modpack"}),
        ] {
            let mut requests = 0;
            let result = super::resolve_modrinth_dependency_with_fetch(
                &serde_json::json!({"project_id":"project"}),
                Some("project"),
                "1.21.1",
                "fabric",
                |_| {
                    requests += 1;
                    Ok(project.clone())
                },
            );
            assert!(result.is_err());
            assert_eq!(requests, 1);
        }
        for class_id in [serde_json::Value::Null, serde_json::json!(4471)] {
            let mut requests = 0;
            let result =
                super::resolve_curseforge_dependency_with_fetch(42, "1.21.1", "fabric", |_| {
                    requests += 1;
                    Ok(serde_json::json!({"data":{"id":42,"classId":class_id}}))
                });
            assert!(result.is_err());
            assert_eq!(requests, 1);
        }
        let mut requests = 0;
        let result = super::resolve_modrinth_dependency_with_fetch(
            &serde_json::json!({"version_id":"v1"}),
            None,
            "1.21.1",
            "fabric",
            |_| {
                requests += 1;
                Ok(serde_json::json!({"id":"v1"}))
            },
        );
        assert!(result.is_err());
        assert_eq!(requests, 1);
    }

    fn resource_zip_bytes() -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file("pack.mcmeta", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(br#"{"pack":{"pack_format":34,"description":"dependency fixture"}}"#)
            .unwrap();
        writer
            .start_file("shaders/test.vsh", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"void main() {}").unwrap();
        writer.finish().unwrap().into_inner()
    }

    struct DependencyFileServer {
        address: String,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl DependencyFileServer {
        fn new(jar: Vec<u8>, zip: Vec<u8>) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let address = format!("http://{}", server.server_addr());
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_stop = stop.clone();
            let thread = std::thread::spawn(move || {
                while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Some(request) = server
                        .recv_timeout(std::time::Duration::from_millis(50))
                        .unwrap()
                    {
                        let body = if request.url().ends_with(".jar") {
                            &jar
                        } else {
                            &zip
                        };
                        let _ = request.respond(tiny_http::Response::from_data(body.clone()));
                    }
                }
            });
            Self {
                address,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for DependencyFileServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            self.thread.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn 混合前置按自身类型下载并在失败取消或重启恢复时撤销() {
        use super::DependencyProjectType::{Mod, ResourcePack, Shader};
        for source in ["mr", "cf"] {
            for outcome in ["dependency", "cancel", "restart"] {
                let fixture = DependencyFixture::new();
                let old_mod = fixture.write_mod("old.jar", "existing", "1.0.0");
                let original_mod = std::fs::read(&old_mod).unwrap();
                let jar_source = fixture.root.join("source.jar");
                write_fabric_mod_jar(&jar_source, "library", "1.0.0");
                let jar = std::fs::read(jar_source).unwrap();
                let resource = resource_zip_bytes();
                let instance_dir = fixture.mods_dir.parent().unwrap();
                let keep = instance_dir.join("resourcepacks").join("keep.zip");
                std::fs::create_dir_all(keep.parent().unwrap()).unwrap();
                std::fs::write(&keep, &resource).unwrap();
                let server = DependencyFileServer::new(jar.clone(), resource.clone());
                let cancel_key = format!("mixed-dependency:{}", fixture.root.display());
                let _cancel_guard = OnlineModCancelGuard::register(&cancel_key, None, None).unwrap();
                let mut installed = fixture.index();
                installed.record_project(source, "102");
                let mut transaction = ModDownloadTransaction::for_instance(
                    &fixture.game_root,
                    "instance",
                    &fixture.mods_dir,
                );
                let mut visited = Default::default();
                let mut names = Vec::new();
                let mut errors = Vec::new();
                let mut paths = Vec::new();
                let http = reqwest::blocking::Client::new();
                for (index, kind, file_name) in [
                    (101, Mod, "library.jar"),
                    (102, ResourcePack, "pack.zip"),
                    (103, Shader, "shader.zip"),
                ] {
                    let bytes = if kind == Mod { &jar } else { &resource };
                    let digest = sha1_smol::Sha1::from(bytes).digest().to_string();
                    let url = format!("{}/{}", server.address, file_name);
                    if source == "mr" {
                        let version_id = format!("version-{}", index);
                        let project_id = index.to_string();
                        let requested = if kind == ResourcePack {
                            None
                        } else {
                            Some(version_id.as_str())
                        };
                        let result = super::download_modrinth_dependency_version(
                            &http,
                            fixture.root.to_str().unwrap(),
                            "instance",
                            "1.21.1",
                            "fabric",
                            Some(&project_id),
                            requested,
                            serde_json::json!({
                                "id":version_id,"project_id":project_id,"game_versions":["1.21.1"],
                                "loaders":if kind == Mod { vec!["fabric"] } else { vec!["minecraft"] },
                                "files":[{"filename":file_name,"url":url,"size":bytes.len(),"hashes":{"sha1":digest}}],
                                "dependencies":if kind == Shader { vec![serde_json::json!({"dependency_type":"required"})] } else { Vec::new() }
                            }),
                            kind,
                            &fixture.mods_dir,
                            &mut visited,
                            &mut installed,
                            &mut names,
                            &mut errors,
                            &mut paths,
                            0,
                            &cancel_key,
                            &mut transaction,
                        );
                        assert!(result.is_ok(), "{result:?}");
                    } else {
                        let result = super::download_curseforge_dependency_file(
                            &http,
                            fixture.root.to_str().unwrap(),
                            "instance",
                            "1.21.1",
                            "4",
                            "fabric",
                            index,
                            serde_json::json!({
                                "id":index+1000,"fileName":file_name,"downloadUrl":url,"fileLength":bytes.len(),
                                "hashes":[{"algo":1,"value":digest}],
                                "gameVersions":if kind == Mod { vec!["1.21.1","Fabric"] } else { vec!["1.21.1"] },
                                "modules":if kind == Mod { Vec::new() } else { vec![serde_json::json!({"name":"existing"})] },
                                "dependencies":if kind == Shader { vec![serde_json::json!({"relationType":3})] } else { Vec::new() }
                            }),
                            kind,
                            &fixture.mods_dir,
                            &mut visited,
                            &mut installed,
                            &mut names,
                            &mut errors,
                            &mut paths,
                            0,
                            &cancel_key,
                            &mut transaction,
                        );
                        assert!(result.is_ok(), "{result:?}");
                    }
                    assert!(instance_dir.join(kind.sub_dir()).join(file_name).is_file());
                }
                assert_eq!(names.len(), 3);
                assert_eq!(paths, ["mods/library.jar"]);
                assert_eq!(errors.len(), 1, "资源前置的必需子依赖仍需递归校验");
                assert!(!fixture.mods_dir.join("pack.zip").exists());
                assert!(!fixture.mods_dir.join("shader.zip").exists());
                if outcome == "restart" {
                    transaction.finished = true;
                    drop(transaction);
                    assert!(
                        crate::mod_update::recover_uncommitted_mod_update_transaction(
                            &fixture.game_root,
                            "instance",
                            &fixture.mods_dir,
                        )
                        .unwrap()
                    );
                } else {
                    let result = if outcome == "cancel" {
                        crate::instance::install_cancel_flag(&cancel_key)
                            .unwrap()
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        finish_mod_download(Ok(()), &mut transaction, &cancel_key)
                    } else {
                        finish_mod_download::<()>(
                            Err(errors.join("; ")),
                            &mut transaction,
                            &cancel_key,
                        )
                    };
                    assert!(result.is_err());
                }
                assert_eq!(std::fs::read(&old_mod).unwrap(), original_mod);
                assert_eq!(std::fs::read(&keep).unwrap(), resource);
                for (kind, file_name) in [
                    (Mod, "library.jar"),
                    (ResourcePack, "pack.zip"),
                    (Shader, "shader.zip"),
                ] {
                    assert!(!instance_dir.join(kind.sub_dir()).join(file_name).exists());
                }
            }
        }
    }

    #[test]
    fn 资源前置精确版本和项目依赖共用本次已选约束() {
        let fixture = DependencyFixture::new();
        let bytes = resource_zip_bytes();
        let sha1 = sha1_smol::Sha1::from(&bytes).digest().to_string();
        let resource_dir = fixture.mods_dir.parent().unwrap().join("resourcepacks");
        std::fs::create_dir_all(&resource_dir).unwrap();
        std::fs::write(resource_dir.join("v1.zip"), &bytes).unwrap();
        let http = reqwest::blocking::Client::new();
        let project = super::DependencyProjectType::ResourcePack;
        for first_exact in [false, true] {
            let mut transaction = ModDownloadTransaction::default();
            let mut visited = Default::default();
            let mut installed = fixture.index();
            let mut invoke =
                |version: &str, exact: bool, transaction: &mut ModDownloadTransaction| {
                    super::download_modrinth_dependency_version(
                        &http,
                        fixture.root.to_str().unwrap(),
                        "instance",
                        "1.21.1",
                        "fabric",
                        Some("resource-project"),
                        exact.then_some(version),
                        serde_json::json!({
                            "id":version,"project_id":"resource-project","game_versions":["1.21.1"],
                            "loaders":["minecraft"],
                            "files":[{"filename":format!("{}.zip",version),"url":"offline://fixture","size":bytes.len(),"hashes":{"sha1":sha1}}],
                            "dependencies": if version == "v2" { vec![serde_json::json!({"dependency_type":"required"})] } else { Vec::new() }
                        }),
                        project,
                        &fixture.mods_dir,
                        &mut visited,
                        &mut installed,
                        &mut Vec::new(),
                        &mut Vec::new(),
                        &mut Vec::new(),
                        0,
                        "",
                        transaction,
                    )
                };
            invoke("v1", first_exact, &mut transaction).unwrap();
            invoke("v2", false, &mut transaction).unwrap();
            assert_eq!(transaction.selected_versions.len(), 1);
            let error = invoke("v2", true, &mut transaction).unwrap_err();
            assert!(error.contains("精确版本依赖冲突"), "{error}");
            assert!(!resource_dir.join("v2.zip").exists());
        }
        let mut transaction = ModDownloadTransaction::default();
        transaction.record_selected_version(super::SelectedModVersion::new(
            "cf",
            "42",
            "100",
            &resource_dir.join("v1.zip"),
        ));
        super::download_curseforge_dependency_file(
            &http,
            fixture.root.to_str().unwrap(),
            "instance",
            "1.21.1",
            "4",
            "fabric",
            42,
            serde_json::json!({"id":200,"fileName":"v2.zip","gameVersions":["1.21.1"],
                "downloadUrl":"offline://fixture","dependencies":[{"relationType":3}]}),
            super::DependencyProjectType::ResourcePack,
            &fixture.mods_dir,
            &mut Default::default(),
            &mut fixture.index(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Vec::new(),
            0,
            "",
            &mut transaction,
        )
        .unwrap();
        assert_eq!(transaction.selected_versions.len(), 1);
        assert!(!resource_dir.join("v2.zip").exists());
    }

    #[test]
    fn 直接下载前置仍拒绝错误游戏版本或_mod_loader() {
        let fixture = DependencyFixture::new();
        let http = reqwest::blocking::Client::new();
        for kind in [
            super::DependencyProjectType::Mod,
            super::DependencyProjectType::ResourcePack,
        ] {
            let mr = serde_json::json!({"game_versions":if kind == super::DependencyProjectType::Mod {
                vec!["1.21.1"] } else { vec!["1.20.1"] }, "loaders":["forge"]});
            let error = super::download_modrinth_dependency_version(
                &http,
                fixture.root.to_str().unwrap(),
                "instance",
                "1.21.1",
                "fabric",
                Some("project"),
                None,
                mr,
                kind,
                &fixture.mods_dir,
                &mut Default::default(),
                &mut fixture.index(),
                &mut Vec::new(),
                &mut Vec::new(),
                &mut Vec::new(),
                0,
                "",
                &mut ModDownloadTransaction::default(),
            )
            .unwrap_err();
            assert!(error.contains("不支持当前"), "{error}");
            let cf = serde_json::json!({"gameVersions":if kind == super::DependencyProjectType::Mod {
                vec!["1.21.1","Forge"] } else { vec!["1.20.1"] }});
            let error = super::download_curseforge_dependency_file(
                &http,
                fixture.root.to_str().unwrap(),
                "instance",
                "1.21.1",
                "4",
                "fabric",
                42,
                cf,
                kind,
                &fixture.mods_dir,
                &mut Default::default(),
                &mut fixture.index(),
                &mut Vec::new(),
                &mut Vec::new(),
                &mut Vec::new(),
                0,
                "",
                &mut ModDownloadTransaction::default(),
            )
            .unwrap_err();
            assert!(error.contains("不支持当前"), "{error}");
        }
    }

    #[test]
    fn 在线共享下载入口的双阶段文件可完整恢复() {
        let fixture = DependencyFixture::new();
        let source = fixture.write_mod("source.part", "main", "1.0.0");
        let body = std::fs::read(&source).unwrap();
        let expected = ExpectedDownloadFile {
            size: Some(body.len() as u64),
            sha1: Some(sha1_smol::Sha1::from(&body).digest().to_string()),
        };
        std::fs::remove_file(source).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/download", server.server_addr());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = stop.clone();
        let server_thread = std::thread::spawn(move || {
            while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(request) = server
                    .recv_timeout(std::time::Duration::from_millis(50))
                    .unwrap()
                {
                    let _ = request.respond(tiny_http::Response::from_data(body.clone()));
                }
            }
        });
        let mut transaction =
            ModDownloadTransaction::for_instance(&fixture.game_root, "instance", &fixture.mods_dir);
        let result = (|| -> Result<(), String> {
            super::download_mod_with_safe_replacement(
                fixture.root.to_str().unwrap(),
                "instance",
                std::slice::from_ref(&url),
                "main.jar",
                None,
                &expected,
                "fabric",
                "1.21.1",
                "mr",
                "main-project",
                "main-version",
                &mut transaction,
            )?;
            for sub_dir in ["resourcepacks", "shaderpacks"] {
                super::download_to_dir_with_candidates(
                    fixture.root.to_str().unwrap(),
                    "instance",
                    std::slice::from_ref(&url),
                    "pack.zip",
                    sub_dir,
                    None,
                    &expected,
                    &mut transaction,
                )?;
            }
            Ok(())
        })();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server_thread.join().unwrap();
        result.unwrap();
        assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 1);
        assert!(transaction
            .created_files
            .iter()
            .any(|path| path.extension().is_some_and(|ext| ext == "part")));
        transaction.finished = true;
        drop(transaction);
        assert!(
            crate::mod_update::recover_uncommitted_mod_update_transaction(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            )
            .unwrap()
        );
        let instance_dir = crate::instance::version_dir(&fixture.game_root, "instance");
        for sub_dir in ["mods", "resourcepacks", "shaderpacks"] {
            assert_eq!(
                std::fs::read_dir(instance_dir.join(sub_dir))
                    .unwrap()
                    .count(),
                0
            );
        }
    }

    #[test]
    fn cf版本后续页失败仍返回已确认的兼容版本() {
        let first = serde_json::json!({
            "data": [{"id": 42, "fileName": "mod.jar", "gameVersions": ["1.20.1", "Fabric"]}],
            "pagination": {"index": 0, "totalCount": 2},
        });
        for second in [
            Err("分页连接失败".to_string()),
            Ok(serde_json::json!({"data": false})),
            Ok(serde_json::json!({
                "data": [{"id": 43, "gameVersions": ["1.20.1", "Fabric"]}],
                "pagination": {"index": 0, "totalCount": 2},
            })),
        ] {
            let mut pages = [Ok(first.clone()), second].into_iter();
            let result = super::collect_curseforge_versions("fabric", "mod", "1.20.1", |_| {
                pages.next().expect("分页不能在失败后继续请求")
            })
            .unwrap();
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].version_id, "42");
        }
        let result = super::collect_curseforge_versions("forge", "mod", "1.20.1", |_| {
            Err("首面不可用".to_string())
        });
        assert!(matches!(result, Err(message) if message == "首面不可用"));
    }

    #[test]
    fn cf版本查询带游戏筛选且分页可越过五百条() {
        let url = super::curseforge_versions_url("123", "fabric", "mod", "1.20.1", 500);
        let parsed = url::Url::parse(&url).unwrap();
        let query: std::collections::HashMap<_, _> = parsed.query_pairs().collect();
        assert_eq!(query.get("gameVersion").unwrap(), "1.20.1");
        assert_eq!(query.get("index").unwrap(), "500");
        assert!(query.contains_key("modLoaderType"));
        let mut index = 0;
        let mut collected = 0;
        loop {
            let count = (501 - index).min(50);
            collected += count;
            let json = serde_json::json!({"pagination":{"index":index,"totalCount":501}});
            match super::next_curseforge_versions_index(&json, index, count).unwrap() {
                Some(next) => index = next,
                None => break,
            }
        }
        assert_eq!(collected, 501);
        let json = serde_json::json!({"pagination":{"index":9950,"totalCount":10001}});
        assert!(super::next_curseforge_versions_index(&json, 9950, 50).is_err());
        assert!(super::next_curseforge_versions_index(
            &serde_json::json!({"pagination":{"index":0}}),
            50,
            50
        )
        .is_err());
    }

    #[test]
    fn 在线安装依赖检查失败恢复旧版并保留原有前置() {
        for (old_requirement, new_requirement, api_version, succeeds) in [
            (">=1", ">=2", "1.0.0", false),
            (">=1", ">=2", "2.0.0", true),
            (">=2", ">=2", "1.0.0", true),
        ] {
            let fixture = DependencyFixture::new();
            let api = fixture.write_mod("api.jar", "api", api_version);
            let api_bytes = std::fs::read(&api).unwrap();
            let write_main = |path: &std::path::Path, requirement: &str, version: &str| {
                let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
                writer
                    .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer
                    .write_all(
                        serde_json::json!({
                            "schemaVersion": 1, "id":"main", "version":version,
                            "depends":{"api":requirement}
                        })
                        .to_string()
                        .as_bytes(),
                    )
                    .unwrap();
                writer.finish().unwrap();
            };
            let original = fixture.mods_dir.join("main-old.jar");
            let backup = fixture.mods_dir.join("main-old.jar.oaoi-online-old");
            let current = fixture.mods_dir.join("main-new.jar");
            write_main(&original, old_requirement, "1.0.0");
            let original_bytes = std::fs::read(&original).unwrap();
            std::fs::rename(&original, &backup).unwrap();
            write_main(&current, new_requirement, "2.0.0");
            let mut transaction = ModDownloadTransaction::for_instance(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            );
            transaction.record(current.clone());
            transaction.record_replacement(original.clone(), backup.clone());
            let validation = transaction.validate_dependencies("fabric", "1.21.1", &Default::default());
            let result = finish_mod_download(validation, &mut transaction, "");
            assert_eq!(result.is_ok(), succeeds, "{result:?}");
            assert_eq!(std::fs::read(&api).unwrap(), api_bytes);
            if succeeds {
                assert!(current.is_file());
                assert!(!original.exists());
            } else {
                assert!(result.unwrap_err().contains("api"));
                assert!(!current.exists());
                assert_eq!(std::fs::read(&original).unwrap(), original_bytes);
            }
            assert!(!backup.exists());
        }
    }

    struct DependencyFixture {
        root: std::path::PathBuf,
        game_root: std::path::PathBuf,
        mods_dir: std::path::PathBuf,
    }

    #[test]
    fn 在线mod拒绝zip替换且无摘要资源保留原文件() {
        let fixture = DependencyFixture::new();
        let original = fixture.write_mod("old.jar", "example", "1.0");
        let mut transaction = ModDownloadTransaction::default();
        let game_dir = fixture.root.to_str().unwrap();
        let error = super::download_mod_with_safe_replacement(
            game_dir,
            "instance",
            &[],
            "new.zip",
            None,
            &ExpectedDownloadFile::default(),
            "fabric",
            "1.21.1",
            "mr",
            "project",
            "version",
            &mut transaction,
        )
        .unwrap_err();
        assert!(error.contains("JAR"));
        assert!(original.is_file());

        let resources = fixture.mods_dir.with_file_name("resourcepacks");
        std::fs::create_dir(&resources).unwrap();
        let existing = resources.join("example.zip");
        std::fs::write(&existing, b"old").unwrap();
        let error = super::download_to_dir_with_candidates(
            game_dir,
            "instance",
            &[],
            "example.zip",
            "resourcepacks",
            None,
            &ExpectedDownloadFile {
                size: Some(3),
                sha1: None,
            },
            &mut transaction,
        )
        .unwrap_err();
        assert!(error.contains("同名文件冲突"));
        assert_eq!(std::fs::read(&existing).unwrap(), b"old");
    }

    impl DependencyFixture {
        fn new() -> Self {
            let root = test_file("dependency-constraints");
            let game_root = root.join(".minecraft");
            let mods_dir = crate::instance::version_dir(&game_root, "instance").join("mods");
            std::fs::create_dir_all(&mods_dir).unwrap();
            Self {
                root,
                game_root,
                mods_dir,
            }
        }

        fn write_mod(&self, file_name: &str, mod_id: &str, version: &str) -> std::path::PathBuf {
            let path = self.mods_dir.join(file_name);
            write_fabric_mod_jar(&path, mod_id, version);
            path
        }

        fn index(&self) -> InstalledDependencyIndex {
            InstalledDependencyIndex::load(&self.game_root, "instance", &self.mods_dir, "fabric")
        }

        fn exact_dependency(
            &self,
            project_id: Option<&str>,
            version_id: &str,
            file_name: &str,
            visited: &mut std::collections::HashSet<String>,
            installed: &mut InstalledDependencyIndex,
            transaction: &mut ModDownloadTransaction,
        ) -> Result<(), String> {
            let path = self.mods_dir.join(file_name);
            let sha1 = crate::downloader::fs::hash_file_sha1(&path).unwrap();
            let mut errors = Vec::new();
            super::download_modrinth_dependency_version(
                &reqwest::blocking::Client::new(),
                self.root.to_str().unwrap(),
                "instance",
                "1.21.1",
                "fabric",
                project_id,
                Some(version_id),
                serde_json::json!({
                    "id": version_id,
                    "project_id": project_id,
                    "game_versions": ["1.21.1"],
                    "loaders": ["fabric"],
                    "files": [{
                        "filename": file_name,
                        "url": "offline://fixture",
                        "hashes": { "sha1": sha1 }
                    }]
                }),
                super::DependencyProjectType::Mod,
                &self.mods_dir,
                visited,
                installed,
                &mut Vec::new(),
                &mut errors,
                &mut Vec::new(),
                0,
                "",
                transaction,
            )?;
            assert!(errors.is_empty());
            Ok(())
        }
    }

    impl Drop for DependencyFixture {
        fn drop(&mut self) {
            let root = self.root.canonicalize().unwrap();
            let temporary_dir = std::env::temp_dir().canonicalize().unwrap();
            assert_eq!(root.parent(), Some(temporary_dir.as_path()));
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-dependency-constraints-"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 重复复用含内嵌包的精确前置后仍保留已安装项目版本() {
        let fixture = DependencyFixture::new();
        let local = fixture.mods_dir.join("b1.jar");
        write_fabric_mod_with_embedded_jars(&local, "library_b", 50);
        let unchanged = std::fs::read(&local).unwrap();
        let mut installed = fixture.index();
        let mut transaction = ModDownloadTransaction::default();
        let mut visited = Default::default();
        for _ in 0..6 {
            fixture
                .exact_dependency(
                    Some("project-b"),
                    "b1",
                    "b1.jar",
                    &mut visited,
                    &mut installed,
                    &mut transaction,
                )
                .unwrap();
        }
        assert!(installed.has_mod_aliases(&["library_b".to_string()]));
        assert!(installed.has_project("mr", "project-b"));
        let mut names = Vec::new();
        let mut errors = Vec::new();
        let mut paths = Vec::new();
        // B2 的地址不可下载；正确保留 B1 时不会访问地址或展开 B2 的子依赖。
        super::download_modrinth_dependency_version(
            &reqwest::blocking::Client::new(),
            fixture.root.to_str().unwrap(),
            "instance",
            "1.21.1",
            "fabric",
            Some("project-b"),
            None,
            serde_json::json!({
                "id": "b2", "project_id": "project-b",
                "game_versions": ["1.21.1"], "loaders": ["fabric"],
                "files": [{"filename": "b2.jar", "url": "offline://fixture"}],
                "dependencies": [{"dependency_type": "required"}]
            }),
            super::DependencyProjectType::Mod,
            &fixture.mods_dir,
            &mut visited,
            &mut installed,
            &mut names,
            &mut errors,
            &mut paths,
            super::MAX_DEPENDENCY_DEPTH - 1,
            "",
            &mut transaction,
        )
        .unwrap();
        assert!(names.is_empty() && errors.is_empty() && paths.is_empty());
        finish_mod_download(Ok(()), &mut transaction, "").unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), unchanged);
        assert!(!fixture.mods_dir.join("b2.jar").exists());
        assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 1);
    }

    #[test]
    fn 两平台候选解析失败或累计预算超限会传播并回滚文件() {
        for source in ["mr", "cf"] {
            for over_budget in [false, true] {
                let fixture = DependencyFixture::new();
                let keep = fixture.mods_dir.join("keep.jar");
                write_fabric_mod_with_embedded_jars(
                    &keep,
                    "keep",
                    if over_budget { 250 } else { 0 },
                );
                let keep_bytes = std::fs::read(&keep).unwrap();
                let original = fixture.write_mod("main-old.jar", "main", "1.0.0");
                let original_bytes = std::fs::read(&original).unwrap();
                let backup = fixture.root.join("main.backup");
                std::fs::rename(&original, &backup).unwrap();
                let current = fixture.write_mod("main-new.jar", "main", "2.0.0");
                let mut transaction = ModDownloadTransaction::default();
                transaction.record(current.clone());
                transaction.record_replacement(original.clone(), backup.clone());
                let mut installed = fixture.index();
                installed.record_file_project(source, "keep-project", "keep.jar");
                let previous_ids = installed.mod_ids.clone();
                let previous_projects = installed.project_ids.clone();
                let candidate = fixture.mods_dir.join("candidate.jar");
                if over_budget {
                    write_fabric_mod_with_embedded_jars(&candidate, "candidate", 7);
                } else {
                    std::fs::write(&candidate, b"not a jar").unwrap();
                }
                transaction.record(candidate.clone());
                let sha1 = crate::downloader::fs::hash_file_sha1(&candidate).unwrap();
                let mut names = Vec::new();
                let mut errors = Vec::new();
                let mut paths = Vec::new();
                let http = reqwest::blocking::Client::new();
                let result = if source == "mr" {
                    super::download_modrinth_dependency_version(
                        &http,
                        fixture.root.to_str().unwrap(),
                        "instance",
                        "1.21.1",
                        "fabric",
                        Some("candidate-project"),
                        None,
                        serde_json::json!({
                            "id": "candidate-version", "project_id": "candidate-project",
                            "game_versions": ["1.21.1"], "loaders": ["fabric"],
                            "files": [{"filename": "candidate.jar", "url": "offline://fixture",
                                "hashes": {"sha1": sha1}}],
                            "dependencies": [{"dependency_type": "required"}]
                        }),
                        super::DependencyProjectType::Mod,
                        &fixture.mods_dir,
                        &mut Default::default(),
                        &mut installed,
                        &mut names,
                        &mut errors,
                        &mut paths,
                        super::MAX_DEPENDENCY_DEPTH - 1,
                        "",
                        &mut transaction,
                    )
                } else {
                    super::download_curseforge_dependency_file(
                        &http,
                        fixture.root.to_str().unwrap(),
                        "instance",
                        "1.21.1",
                        "4",
                        "fabric",
                        42,
                        serde_json::json!({
                            "id": 1001, "fileName": "candidate.jar",
                            "downloadUrl": "offline://fixture", "gameVersions": ["1.21.1", "Fabric"],
                            "hashes": [{"algo": 1, "value": sha1}],
                            "dependencies": [{"relationType": 3}]
                        }),
                        super::DependencyProjectType::Mod,
                        &fixture.mods_dir,
                        &mut Default::default(),
                        &mut installed,
                        &mut names,
                        &mut errors,
                        &mut paths,
                        super::MAX_DEPENDENCY_DEPTH - 1,
                        "",
                        &mut transaction,
                    )
                };
                let error = result.as_ref().unwrap_err();
                assert!(error.contains("读取 mods/candidate.jar 的 Mod 身份失败"));
                assert!(error.contains(if over_budget {
                    "内嵌 JAR 累计数量超过检测限制"
                } else {
                    "读取 Jar 失败"
                }));
                assert_eq!(installed.mod_ids, previous_ids);
                assert_eq!(installed.project_ids, previous_projects);
                assert!(!installed.active_files.contains("mods/candidate.jar"));
                assert!(names.is_empty() && errors.is_empty() && paths.is_empty());
                assert!(candidate.exists() && current.exists() && !original.exists());
                let expected_error = error.clone();
                assert_eq!(
                    finish_mod_download(result, &mut transaction, "").unwrap_err(),
                    expected_error
                );
                assert_eq!(std::fs::read(&original).unwrap(), original_bytes);
                assert_eq!(std::fs::read(&keep).unwrap(), keep_bytes);
                assert!(!candidate.exists() && !current.exists() && !backup.exists());
                assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 2);
            }
        }
    }

    #[test]
    fn 两平台前置到达上限时只拦截尚未满足的必需依赖() {
        let fixture = DependencyFixture::new();
        let game_dir = fixture.root.to_str().unwrap();
        let http = reqwest::blocking::Client::new();
        let mut installed = fixture.index();
        installed.record_project("mr", "installed");
        installed.record_project("cf", "42");
        let mut transaction = ModDownloadTransaction::default();
        for (mr, cf, blocked) in [
            (vec![], vec![], false),
            (
                vec![serde_json::json!({"dependency_type": "optional", "project_id": "optional"})],
                vec![serde_json::json!({"relationType": 2, "modId": 43})],
                false,
            ),
            (
                vec![serde_json::json!({"dependency_type": "required", "project_id": "installed"})],
                vec![serde_json::json!({"relationType": 3, "modId": 42})],
                false,
            ),
            (
                vec![serde_json::json!({"dependency_type": "required", "project_id": "missing"})],
                vec![serde_json::json!({"relationType": 3, "modId": 43})],
                true,
            ),
        ] {
            let mut mr_errors = Vec::new();
            let mut cf_errors = Vec::new();
            super::download_modrinth_required_dependencies(
                &http, game_dir, "instance", "1.21.1", "fabric", &mr,
                &mut Default::default(), &mut installed, &mut Vec::new(), &mut mr_errors,
                &mut Vec::new(), super::MAX_DEPENDENCY_DEPTH, "", &mut transaction,
            ).unwrap();
            super::download_curseforge_required_dependencies(
                &http, game_dir, "instance", "1.21.1", "4", "fabric", &cf,
                &mut Default::default(), &mut installed, &mut Vec::new(), &mut cf_errors,
                &mut Vec::new(), super::MAX_DEPENDENCY_DEPTH, "", &mut transaction,
            ).unwrap();
            for errors in [mr_errors, cf_errors] {
                assert_eq!(errors.len(), usize::from(blocked));
                assert!(errors.iter().all(|error| error.contains("层级过深")));
            }
        }
        assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 0);
    }

    #[test]
    fn 保留本地前置时不递归_mr_或_cf_远端候选的依赖() {
        let fixture = DependencyFixture::new();
        let local = fixture.write_mod("b1.jar", "library_b", "1.0.0");
        let unchanged = std::fs::read(&local).unwrap();
        let mut installed = fixture.index();
        installed.record_project("mr", "project-b");
        installed.record_project("cf", "42");
        let mut errors = Vec::new();
        let mut names = Vec::new();
        let mut paths = Vec::new();
        let mut transaction = ModDownloadTransaction::default();
        let http = reqwest::blocking::Client::new();
        super::download_modrinth_dependency_version(
            &http,
            fixture.root.to_str().unwrap(),
            "instance",
            "1.21.1",
            "fabric",
            Some("project-b"),
            None,
            serde_json::json!({"id":"b2", "project_id":"project-b",
                "dependencies":[{"dependency_type":"required", "project_id":"unneeded-child"}],
                "game_versions":["1.21.1"],"loaders":["fabric"]}),
            super::DependencyProjectType::Mod,
            &fixture.mods_dir,
            &mut Default::default(),
            &mut installed,
            &mut names,
            &mut errors,
            &mut paths,
            super::MAX_DEPENDENCY_DEPTH - 1,
            "",
            &mut transaction,
        )
        .unwrap();
        super::download_curseforge_dependency_file(
            &http,
            fixture.root.to_str().unwrap(),
            "instance",
            "1.21.1",
            "4",
            "fabric",
            42,
            serde_json::json!({"id":2000, "fileName":"b2.jar",
                "dependencies":[{"relationType":3, "modId":43}],
                "gameVersions":["1.21.1","Fabric"]}),
            super::DependencyProjectType::Mod,
            &fixture.mods_dir,
            &mut Default::default(),
            &mut installed,
            &mut names,
            &mut errors,
            &mut paths,
            super::MAX_DEPENDENCY_DEPTH - 1,
            "",
            &mut transaction,
        )
        .unwrap();
        assert!(errors.is_empty() && names.is_empty() && paths.is_empty());
        assert_eq!(std::fs::read(local).unwrap(), unchanged);
        assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 1);
    }

    #[test]
    fn 丢弃同_id_候选后标记未选中且不保留候选项目身份() {
        let fixture = DependencyFixture::new();
        let original = fixture.write_mod("b1.jar", "library_b", "1.0.0");
        let mut installed = fixture.index();
        let staged = fixture.write_mod("b2.part", "library_b", "2.0.0");
        let candidate = fixture.mods_dir.join("b2.jar");
        let mut transaction = ModDownloadTransaction::default();
        let hash = crate::downloader::fs::hash_file_sha1(&staged).unwrap();
        super::publish_online_file(&staged, &candidate, &hash, None, &mut transaction).unwrap();
        installed.record_file_project("mr", "remote-project", "b2.jar");
        assert!(!installed
            .retain_dependency_candidate(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
                "fabric",
                "b2.jar",
                true,
                &mut transaction,
            )
            .unwrap());
        assert!(original.exists() && !candidate.exists());
        assert!(!installed.has_project("mr", "remote-project"));
        assert!(!installed.file_projects.contains_key("mods/b2.jar"));
        assert!(installed.has_mod_aliases(&["library_b".to_string()]));

        fixture.write_mod("other.jar", "other_library", "1.0.0");
        assert!(installed
            .retain_dependency_candidate(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
                "fabric",
                "other.jar",
                true,
                &mut transaction,
            )
            .unwrap());
    }

    #[test]
    fn 前置归档只有部分顶层身份重叠时保留完整候选() {
        let fixture = DependencyFixture::new();
        let write_jar = |name: &str, metadata: &str| {
            let path = fixture.mods_dir.join(name);
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            zip.start_file("META-INF/mods.toml", zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(metadata.as_bytes()).unwrap();
            zip.finish().unwrap();
            path
        };
        let original = write_jar("original.jar", "[[mods]]\nmodId='common'\nversion='1'");
        let mut installed =
            InstalledDependencyIndex::load(&fixture.game_root, "instance", &fixture.mods_dir, "forge");
        let staged = write_jar(
            "combined.part", "[[mods]]\nmodId='common'\nversion='1'\n[[mods]]\nmodId='needed'\nversion='1'",
        );
        let combined = fixture.mods_dir.join("combined.jar");
        let mut transaction = ModDownloadTransaction::default();
        let sha1 = crate::downloader::fs::hash_file_sha1(&staged).unwrap();
        super::publish_online_file(&staged, &combined, &sha1, None, &mut transaction).unwrap();

        assert!(installed.retain_dependency_candidate(
            &fixture.game_root, "instance", &fixture.mods_dir, "forge", "combined.jar",
            true, &mut transaction,
        ).unwrap());
        assert!(installed.has_mod_aliases(&["needed".to_string()]));
        assert!(original.exists() && combined.exists());
    }

    #[test]
    fn 同图精确前置冲突会拒绝替换并回滚旧版() {
        let fixture = DependencyFixture::new();
        let old = fixture.write_mod("b0.jar", "library_b", "0.1.0");
        let original = std::fs::read(&old).unwrap();
        let mut installed = fixture.index();
        let mut transaction = ModDownloadTransaction::default();
        let main = fixture.write_mod("a.jar", "main_a", "1.0.0");
        transaction.record(main.clone());
        let first = fixture.write_mod("b1.jar", "library_b", "1.0.0");
        transaction.record(first.clone());
        let mut visited = Default::default();
        // A -> B1 与 A -> D -> B2 共用事务；B1 先安全替换磁盘旧版 B0。
        fixture
            .exact_dependency(
                Some("project-b"),
                "b1",
                "b1.jar",
                &mut visited,
                &mut installed,
                &mut transaction,
            )
            .unwrap();
        assert!(!old.exists() && first.exists());
        let branch = fixture.write_mod("d.jar", "branch_d", "1.0.0");
        transaction.record(branch.clone());
        let second = fixture.write_mod("b2.jar", "library_b", "2.0.0");
        transaction.record(second.clone());
        let result = fixture.exact_dependency(
            Some("project-b"),
            "b2",
            "b2.jar",
            &mut visited,
            &mut installed,
            &mut transaction,
        );
        assert!(result.as_ref().unwrap_err().contains("精确版本依赖冲突"));
        assert!(first.exists());
        assert!(finish_mod_download(result, &mut transaction, "").is_err());
        assert_eq!(std::fs::read(&old).unwrap(), original);
        assert!(!main.exists() && !branch.exists() && !first.exists() && !second.exists());
        assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 1);
    }

    #[test]
    fn 缺少项目_id_仍以_mod_id_拒绝不同精确版本且允许无关项目() {
        let fixture = DependencyFixture::new();
        let first = fixture.write_mod("b1.jar", "library_b", "1.0.0");
        let mut installed = fixture.index();
        let mut transaction = ModDownloadTransaction::default();
        let mut visited = Default::default();
        fixture
            .exact_dependency(
                None,
                "b1",
                "b1.jar",
                &mut visited,
                &mut installed,
                &mut transaction,
            )
            .unwrap();
        fixture.write_mod("other.jar", "other_library", "1.0.0");
        fixture
            .exact_dependency(
                Some("unrelated"),
                "other-v1",
                "other.jar",
                &mut visited,
                &mut installed,
                &mut transaction,
            )
            .unwrap();
        fixture.write_mod("b2.jar", "library_b", "2.0.0");
        let error = fixture
            .exact_dependency(
                None,
                "b2",
                "b2.jar",
                &mut visited,
                &mut installed,
                &mut transaction,
            )
            .unwrap_err();
        assert!(error.contains("精确版本依赖冲突"));
        assert!(first.exists());
        transaction.rollback().unwrap();
    }

    #[test]
    fn 已遍历的版本仍会锁定精确要求且重复同版本不冲突() {
        let fixture = DependencyFixture::new();
        fixture.write_mod("b1.jar", "library_b", "1.0.0");
        let mut installed = fixture.index();
        let mut transaction = ModDownloadTransaction::default();
        let mut visited = std::collections::HashSet::from(["mr-version:b1".to_string()]);
        for _ in 0..2 {
            fixture
                .exact_dependency(
                    Some("project-b"),
                    "b1",
                    "b1.jar",
                    &mut visited,
                    &mut installed,
                    &mut transaction,
                )
                .unwrap();
        }
        assert!(!transaction.selected_versions.is_empty());
        fixture.write_mod("b2.jar", "changed_primary_id", "2.0.0");
        let error = fixture
            .exact_dependency(
                Some("project-b"),
                "b2",
                "b2.jar",
                &mut visited,
                &mut installed,
                &mut transaction,
            )
            .unwrap_err();
        assert!(error.contains("精确版本依赖冲突"));
        transaction.rollback().unwrap();
    }

    #[test]
    fn 主_mod_选定版本不能被精确前置覆盖() {
        let fixture = DependencyFixture::new();
        let main = fixture.write_mod("main.jar", "main_a", "1.0.0");
        let sha1 = crate::downloader::fs::hash_file_sha1(&main).unwrap();
        let mut transaction = ModDownloadTransaction::default();
        super::download_mod_with_safe_replacement(
            fixture.root.to_str().unwrap(),
            "instance",
            &["offline://fixture".to_string()],
            "main.jar",
            None,
            &ExpectedDownloadFile {
                size: None,
                sha1: Some(sha1),
            },
            "fabric",
            "1.21.1",
            "mr",
            "main-project",
            "main-v1",
            &mut transaction,
        )
        .unwrap();
        fixture.write_mod("main-v2.jar", "main_a", "2.0.0");
        let error = fixture
            .exact_dependency(
                Some("main-project"),
                "main-v2",
                "main-v2.jar",
                &mut Default::default(),
                &mut fixture.index(),
                &mut transaction,
            )
            .unwrap_err();
        assert!(error.contains("精确版本依赖冲突"));
        assert!(main.exists());
        transaction.rollback().unwrap();
    }

    #[test]
    fn 在线前置索引刷新同步_connector_上下文及文件项目身份() {
        let root = test_file("dependency-index");
        let safe_name = "test-instance";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let fabric_path = mods_dir.join("library.jar");
        write_fabric_mod_jar(&fabric_path, "fabric_library", "1.0.0");
        let quilt_path = mods_dir.join("quilt.jar");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&quilt_path).unwrap());
        writer
            .start_file("quilt.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(br#"{"quilt_loader":{"id":"quilt_only"}}"#)
            .unwrap();
        writer.finish().unwrap();

        let mut installed = InstalledDependencyIndex::load(&root, safe_name, &mods_dir, "forge");
        installed.record_file_project("mr", "fabric-project", "library.jar");
        installed.record_file_project("cf", "123", "quilt.jar");
        assert!(installed.mod_ids.is_empty());
        assert!(!installed.has_project("mr", "fabric-project"));
        assert!(!installed.has_project("cf", "123"));

        let connector_path = mods_dir.join("connector.jar");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&connector_path).unwrap());
        writer
            .start_file(
                "META-INF/mods.toml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer.write_all(b"[[mods]]\nmodId='connector'").unwrap();
        writer.finish().unwrap();
        installed
            .refresh(&root, safe_name, &mods_dir, "forge", Some("connector.jar"))
            .unwrap();
        installed.record_file_project("mr", "connector-project", "connector.jar");
        assert!(installed.has_mod_aliases(&["fabric_library".to_string()]));
        assert!(installed.has_project("mr", "fabric-project"));
        assert!(installed.has_project("mr", "connector-project"));
        assert!(!installed.has_mod_aliases(&["quilt_only".to_string()]));
        assert!(!installed.has_project("cf", "123"));

        std::fs::remove_file(&connector_path).unwrap();
        installed
            .refresh(&root, safe_name, &mods_dir, "forge", Some("connector.jar"))
            .unwrap();
        assert!(installed.mod_ids.is_empty());
        assert!(installed.project_ids.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线前置索引不接受错误_loader_文件或解析失败的项目身份() {
        let root = test_file("dependency-index-invalid");
        let safe_name = "test-instance";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        write_fabric_mod_jar(&mods_dir.join("valid.jar"), "valid_mod", "1.0.0");
        let mut installed = InstalledDependencyIndex::load(&root, safe_name, &mods_dir, "fabric");
        let mut writer =
            zip::ZipWriter::new(std::fs::File::create(mods_dir.join("wrong-loader.jar")).unwrap());
        writer
            .start_file(
                "META-INF/mods.toml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer.write_all(b"[[mods]]\nmodId='wrong_mod'").unwrap();
        writer.finish().unwrap();
        std::fs::write(mods_dir.join("broken.jar"), b"not a jar").unwrap();

        installed
            .refresh(&root, safe_name, &mods_dir, "fabric", None)
            .unwrap();
        installed.record_file_project("mr", "wrong-project", "wrong-loader.jar");
        installed.record_file_project("cf", "999", "broken.jar");
        installed.record_file_project("mr", "valid-project", "valid.jar");
        assert!(installed.has_mod_aliases(&["valid_mod".to_string()]));
        assert!(!installed.has_mod_aliases(&["wrong_mod".to_string()]));
        assert!(!installed.has_project("mr", "wrong-project"));
        assert!(!installed.has_project("cf", "999"));
        assert!(installed.has_project("mr", "valid-project"));

        write_fabric_mod_jar(&mods_dir.join("valid.jar"), "replacement_mod", "1.0.0");
        installed
            .refresh(&root, safe_name, &mods_dir, "fabric", Some("valid.jar"))
            .unwrap();
        assert!(installed.has_mod_aliases(&["replacement_mod".to_string()]));
        assert!(!installed.has_mod_aliases(&["valid_mod".to_string()]));
        assert!(!installed.has_project("mr", "valid-project"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线候选去重不会使用非当前描述符或_provides_身份() {
        let root = test_file("dependency-index-candidate");
        let safe_name = "test-instance";
        let mods_dir = crate::instance::version_dir(&root, safe_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        write_fabric_mod_jar(&mods_dir.join("existing.jar"), "existing_id", "1.0.0");
        let mut installed = InstalledDependencyIndex::load(&root, safe_name, &mods_dir, "fabric");
        let previous_ids = installed.mod_ids.clone();
        let candidate_path = mods_dir.join("candidate.jar");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&candidate_path).unwrap());
        writer
            .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(br#"{"schemaVersion":1,"id":"required_id","provides":["existing_id"]}"#)
            .unwrap();
        writer
            .start_file(
                "META-INF/mods.toml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer.write_all(b"[[mods]]\nmodId='existing_id'").unwrap();
        writer.finish().unwrap();

        installed
            .refresh(&root, safe_name, &mods_dir, "fabric", Some("candidate.jar"))
            .unwrap();
        let candidate_ids = installed
            .metadata
            .active_primary_ids("candidate.jar", "fabric");
        assert_eq!(
            candidate_ids,
            std::collections::HashSet::from(["required_id".to_string()])
        );
        assert!(!super::mod_id_sets_overlap(&previous_ids, &candidate_ids));
        assert!(super::mod_id_sets_overlap(
            &previous_ids,
            &crate::mod_analyzer::read_primary_mod_ids_from_file(&candidate_path).unwrap()
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 主_mod_替换和复用只比较双方当前_loader身份且支持回滚() {
        for source in ["mr", "cf"] {
            for reused in [false, true] {
                for rollback in [false, true] {
                    let fixture = DependencyFixture::new();
                    let old = fixture.write_mod("old.jar", "main", "1");
                    let original = std::fs::read(&old).unwrap();
                    let keep = fixture.write_mod("keep.jar", "unrelated", "1");
                    let keep_bytes = std::fs::read(&keep).unwrap();
                    let other = fixture.mods_dir.join("other.jar");
                    write_primary_descriptor_jar(
                        &other,
                        &[
                            ("fabric.mod.json", r#"{"id":"other","version":"1"}"#),
                            ("META-INF/mods.toml", "[[mods]]\nmodId='main'\nversion='1'"),
                        ],
                    );
                    let other_bytes = std::fs::read(&other).unwrap();
                    let source_path = fixture.root.join("source.jar");
                    let alias = if rollback { "unrelated" } else { "compat_main" };
                    let fabric_descriptor = serde_json::json!({
                        "schemaVersion": 1, "id": "main", "version": "2", "provides": [alias]
                    })
                    .to_string();
                    write_primary_descriptor_jar(
                        &source_path,
                        &[
                            ("fabric.mod.json", &fabric_descriptor),
                            (
                                "META-INF/mods.toml",
                                "[[mods]]\nmodId='unrelated'\nversion='2'",
                            ),
                        ],
                    );
                    let bytes = std::fs::read(&source_path).unwrap();
                    let expected = ExpectedDownloadFile {
                        size: Some(bytes.len() as u64),
                        sha1: Some(crate::downloader::fs::hash_file_sha1(&source_path).unwrap()),
                    };
                    let final_path = fixture.mods_dir.join("current.jar");
                    if reused {
                        std::fs::write(&final_path, &bytes).unwrap();
                    }
                    let server = DependencyFileServer::new(bytes.clone(), Vec::new());
                    let mut transaction = ModDownloadTransaction::for_instance(
                        &fixture.game_root,
                        "instance",
                        &fixture.mods_dir,
                    );
                    let (_, downloaded) = super::download_mod_with_safe_replacement(
                        fixture.root.to_str().unwrap(),
                        "instance",
                        &[format!("{}/current.jar", server.address)],
                        "current.jar",
                        None,
                        &expected,
                        "fabric",
                        "1.21.1",
                        source,
                        "42",
                        "100",
                        &mut transaction,
                    )
                    .unwrap();
                    assert_eq!(downloaded, !reused);
                    assert_eq!(transaction.replaced_files.len(), 1);
                    assert_eq!(
                        transaction.selected_versions[0].mod_ids,
                        std::collections::HashSet::from(["main".to_string()])
                    );
                    assert!(!old.exists());
                    assert_eq!(std::fs::read(&keep).unwrap(), keep_bytes);
                    assert_eq!(std::fs::read(&other).unwrap(), other_bytes);
                    if rollback {
                        if !reused {
                            assert!(transaction
                                .validate_dependencies("fabric", "1.21.1", &Default::default())
                                .unwrap_err()
                                .contains("unrelated"));
                        }
                        transaction.rollback().unwrap();
                        assert_eq!(std::fs::read(&old).unwrap(), original);
                        assert_eq!(final_path.exists(), reused);
                    } else {
                        let validation = transaction.validate_dependencies("fabric", "1.21.1", &Default::default());
                        finish_mod_download(validation, &mut transaction, "").unwrap();
                        assert!(!old.exists());
                        assert_eq!(std::fs::read(final_path).unwrap(), bytes);
                    }
                    assert_eq!(std::fs::read(keep).unwrap(), keep_bytes);
                    assert_eq!(std::fs::read(other).unwrap(), other_bytes);
                }
            }
        }
    }

    #[test]
    fn 主_mod_替换按quilt及目录connector兼容上下文选择身份() {
        for (loader, connector, active) in [
            ("fabric", false, true),
            ("quilt", false, true),
            ("forge", false, false),
            ("forge", true, true),
            ("neoforge", false, false),
            ("neoforge", true, true),
        ] {
            let fixture = DependencyFixture::new();
            let old = fixture.write_mod("old.jar", "library", "1");
            let staged = fixture.write_mod("new.part", "library", "2");
            if connector {
                let descriptor = if loader == "forge" {
                    "META-INF/mods.toml"
                } else {
                    "META-INF/neoforge.mods.toml"
                };
                write_primary_descriptor_jar(
                    &fixture.mods_dir.join("connector.jar"),
                    &[(descriptor, "[[mods]]\nmodId='connectormod'\nversion='1'")],
                );
            }
            let (ids, conflicts) = conflicting_active_mod_paths(
                &fixture.mods_dir,
                &staged,
                &fixture.mods_dir.join("new.jar"),
                loader,
                "1.21.1",
                None,
            )
            .unwrap();
            assert_eq!(ids.contains("library"), active, "{loader} {connector}");
            assert_eq!(test_conflict_paths(&conflicts), if active { vec![old] } else { Vec::new() });
        }

        let fixture = DependencyFixture::new();
        let old = fixture.mods_dir.join("old.jar");
        write_primary_descriptor_jar(
            &old,
            &[(
                "quilt.mod.json",
                r#"{"quilt_loader":{"id":"quilt_main","version":"1"}}"#,
            )],
        );
        let keep = fixture.write_mod("keep.jar", "fabric_fallback", "1");
        let staged = fixture.mods_dir.join("new.part");
        write_primary_descriptor_jar(
            &staged,
            &[
                (
                    "quilt.mod.json",
                    r#"{"quilt_loader":{"id":"quilt_main","version":"2"}}"#,
                ),
                (
                    "fabric.mod.json",
                    r#"{"id":"fabric_fallback","version":"2"}"#,
                ),
            ],
        );
        let (ids, conflicts) = conflicting_active_mod_paths(
            &fixture.mods_dir,
            &staged,
            &fixture.mods_dir.join("new.jar"),
            "quilt",
            "1.21.1",
            None,
        )
        .unwrap();
        assert_eq!(
            ids,
            std::collections::HashSet::from(["quilt_main".to_string()])
        );
        assert_eq!(test_conflict_paths(&conflicts), vec![old]);
        assert!(keep.exists());
    }

    #[test]
    fn 主_mod_替换保留多顶层身份和旧版neoforge兼容() {
        for (loader, mc_version, active) in [
            ("forge", "1.20.1", true),
            ("neoforge", "1.20.1", true),
            ("neoforge", "1.20.2", false),
        ] {
            let fixture = DependencyFixture::new();
            let mut old_paths = Vec::new();
            for id in ["first", "second"] {
                let path = fixture.mods_dir.join(format!("{id}.jar"));
                write_primary_descriptor_jar(
                    &path,
                    &[(
                        "META-INF/mods.toml",
                        &format!("[[mods]]\nmodId='{id}'\nversion='1'"),
                    )],
                );
                old_paths.push(path);
            }
            let staged = fixture.mods_dir.join("new.part");
            write_primary_descriptor_jar(
                &staged,
                &[(
                    "META-INF/mods.toml",
                    "[[mods]]\nmodId='first'\nversion='2'\n[[mods]]\nmodId='second'\nversion='2'",
                )],
            );
            let (ids, conflicts) = conflicting_active_mod_paths(
                &fixture.mods_dir,
                &staged,
                &fixture.mods_dir.join("new.jar"),
                loader,
                mc_version,
                None,
            )
            .unwrap();
            assert_eq!(ids.len(), if active { 2 } else { 0 });
            assert_eq!(test_conflict_paths(&conflicts), if active { old_paths } else { Vec::new() });
        }
    }

    #[test]
    fn 同名下载文件必须通过元数据校验() {
        let path = test_file("existing-mod.jar");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"oaoi-mod-download-test").unwrap();
        drop(file);
        let (sha1, _, _, size) = crate::modpack_export::hash_update_candidate(&path).unwrap();

        let expected = ExpectedDownloadFile {
            size: Some(size),
            sha1: Some(sha1),
        };
        assert!(validate_existing_download(&path, "existing-mod.jar", &expected, None).is_ok());
        assert!(super::validate_existing_dependency(&path, "existing-mod.jar", &expected, None).is_ok());
        let same_size = ExpectedDownloadFile {
            size: Some(size),
            sha1: None,
        };
        assert!(
            super::validate_existing_dependency(&path, "existing-mod.jar", &same_size, None)
                .unwrap_err()
                .contains("前置缺少可比对的 SHA-1")
        );
        assert!(validate_existing_download(
            &path,
            "existing-mod.jar",
            &ExpectedDownloadFile {
                size: Some(size + 1),
                sha1: None,
            },
            None,
        )
        .is_err());
        assert!(validate_existing_download(
            &path,
            "existing-mod.jar",
            &ExpectedDownloadFile::default(),
            None,
        )
        .is_err());
        assert!(validate_new_download(
            &path,
            "downloaded-mod.jar",
            &ExpectedDownloadFile {
                size: Some(size + 1),
                sha1: None,
            },
            None,
        )
        .is_err());

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn 相同取消名称不能覆盖已有任务() {
        let name = format!(
            "online-mod-test-{}-{}",
            std::process::id(),
            super::MOD_DOWNLOAD_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let first = OnlineModCancelGuard::register(&name, None, None).unwrap();
        assert!(OnlineModCancelGuard::register(&name, None, None).is_err());
        drop(first);
        assert!(OnlineModCancelGuard::register(&name, None, None).is_ok());
    }

    #[test]
    fn 在线下载等待实例锁期间可以取消() {
        let cancel_name = format!("mod-queue-test-{:032x}", rand::random::<u128>());
        let _registration = super::OnlineModCancelGuard::register(&cancel_name, None, None).unwrap();
        let root = std::env::temp_dir().join(&cancel_name);
        std::fs::create_dir(&root).unwrap();
        let lock = crate::transaction_lock::TransactionLock::new(root.join("测试.lock"));
        let occupied = lock.lock().unwrap();
        let (entered, waiting) = std::sync::mpsc::channel();
        let (finished, result) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                entered.send(()).unwrap();
                let error = super::wait_for_online_mod_lock(&lock, &cancel_name).err();
                finished.send(error).unwrap();
            });
            waiting
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            crate::instance::cancel_install_task(&cancel_name).unwrap();
            let cancelled = result.recv_timeout(std::time::Duration::from_secs(2));
            drop(occupied);
            assert_eq!(cancelled.unwrap().as_deref(), Some("用户取消下载"));
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 不同游戏目录的同名在线_mod_任务互不冲突() {
        let first = online_mod_cancel_key("C:/games/a", "实例", "project", Some("version"));
        let second = online_mod_cancel_key("C:/games/b", "实例", "project", Some("version"));
        assert_ne!(first, second);
    }

    #[test]
    fn 放宽_modrinth_查询后仍校验_loader() {
        let fabric = serde_json::json!({ "loaders": ["fabric", "quilt"] });
        assert!(modrinth_version_matches_loader(
            &fabric, "fabric", "mod", "1.20.1"
        ));
        assert!(!modrinth_version_matches_loader(
            &fabric, "forge", "mod", "1.20.1"
        ));
        assert!(modrinth_version_matches_loader(
            &fabric,
            "forge",
            "resourcepack",
            "1.20.1"
        ));
    }

    #[test]
    fn 手动选择版本仍校验游戏版本和_loader() {
        let modrinth = serde_json::json!({
            "game_versions": ["1.21.1"],
            "loaders": ["fabric"]
        });
        assert!(modrinth_version_matches_game(&modrinth, "1.21.1"));
        assert!(!modrinth_version_matches_game(&modrinth, "1.20.1"));

        let curseforge = serde_json::json!({
            "gameVersions": ["1.21.1", "Fabric"]
        });
        assert!(curseforge_file_matches_instance(
            &curseforge,
            "1.21.1",
            "fabric",
            "mod"
        ));
        assert!(!curseforge_file_matches_instance(
            &curseforge,
            "1.20.1",
            "fabric",
            "mod"
        ));
        assert!(!curseforge_file_matches_instance(
            &curseforge,
            "1.21.1",
            "forge",
            "mod"
        ));
    }

    #[test]
    fn modrinth_前置允许仅提供_version_id() {
        let dependency = serde_json::json!({
            "dependency_type": "required",
            "version_id": "version-only"
        });
        let (project_id, version_id) = modrinth_dependency_ids(&dependency);
        assert_eq!(project_id, None);
        assert_eq!(version_id, Some("version-only"));
        assert_eq!(
            modrinth_dependency_version_url(
                &dependency,
                None,
                "1.21.1",
                "fabric",
                super::DependencyProjectType::Mod
            )
            .unwrap(),
            "https://api.modrinth.com/v2/version/version-only"
        );
    }

    #[test]
    fn 已安装前置支持项目_id_并严格区分_mod_id() {
        let mut installed = InstalledDependencyIndex::default();
        installed.record_project("mr", "ProjectABC");
        installed.record_mod_id("fabric-api-base");

        assert!(installed.has_project("mr", "ProjectABC"));
        assert!(!installed.has_project("mr", "projectabc"));
        assert!(!installed.has_mod_aliases(&["fabric_api_base".to_string()]));
        assert!(installed.has_mod_aliases(&["FABRIC-API-BASE".to_string()]));
        assert!(!installed.has_project("cf", "projectabc"));
    }

    #[test]
    fn 指定_modrinth_version_id_不能被项目旧版跳过() {
        let mut installed = InstalledDependencyIndex::default();
        installed.record_project("mr", "project-abc");
        installed.record_mod_id("same_mod");

        assert!(installed_mod_satisfies_modrinth_dependency(
            None,
            "project-abc",
            &installed
        ));
        assert!(!installed_mod_satisfies_modrinth_dependency(
            Some("required-version"),
            "project-abc",
            &installed
        ));
    }

    #[test]
    fn 同名但身份不同的_mod_保留原文件() {
        let fixture = DependencyFixture::new();
        let old_path = fixture.write_mod("same.jar", "old_mod", "1");
        let staged_path = fixture.write_mod("stage.part", "other_mod", "2");
        let original = std::fs::read(&old_path).unwrap();

        let error = conflicting_active_mod_paths(
            &fixture.mods_dir,
            &staged_path,
            &old_path,
            "fabric",
            "1.21.1",
            None,
        )
        .unwrap_err();
        assert!(error.contains("已保留原文件"));
        assert_eq!(std::fs::read(old_path).unwrap(), original);
    }

    #[test]
    fn 同项目缓存只替换活动且哈希匹配的旧文件() {
        let fixture = DependencyFixture::new();
        let cache_dir = fixture
            .game_root
            .join("launcher-data")
            .join("mod-update-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let old = fixture.write_mod("old.jar", "old_id", "1");
        let foreign = fixture.mods_dir.join("forge.jar");
        write_primary_descriptor_jar(
            &foreign,
            &[(
                "META-INF/mods.toml",
                "[[mods]]\nmodId='forge_id'\nversion='1'",
            )],
        );
        let other_project = fixture.write_mod("other.jar", "new_id", "1");
        let staged = fixture.write_mod("new.part", "new_id", "2");
        let final_path = fixture.mods_dir.join("new.jar");
        let entry = |path: &std::path::Path, project: &str| {
            let file_name = path.file_name().unwrap().to_str().unwrap();
            serde_json::json!({
                "fileName": file_name,
                "rel": format!("mods/{}", file_name),
                "size": std::fs::metadata(path).unwrap().len(),
                "modifiedMs": 0,
                "sha1": crate::downloader::fs::hash_file_sha1(path).unwrap(),
                "modrinthProjectId": project,
                "modrinthVersionId": "version-old"
            })
        };
        let mut installed_entry = entry(&old, "PROJECT-ABC");
        installed_entry["installedProject"] =
            serde_json::json!({"source": "modrinth", "projectId": "PROJECT-ABC"});
        installed_entry["curseforgeProjectId"] = serde_json::json!(123);
        installed_entry["curseforgeFileId"] = serde_json::json!(456);
        let cache_path = cache_dir.join("instance.json");
        let mut cache = serde_json::json!({
                "version": crate::mod_update::UPDATE_CACHE_VERSION,
                "name": "instance",
                "mcVersion": "1.21.1",
                "loader": "fabric",
                "checkedAt": 0,
                "files": {
                    "old.jar": installed_entry,
                    "forge.jar": entry(&foreign, "PROJECT-ABC"),
                    "other.jar": entry(&other_project, "project-abc")
                }
        });
        let project = super::ReplacementProject {
            game_root: &fixture.game_root,
            instance_name: "instance",
            source: "mr",
            project_id: "PROJECT-ABC",
        };
        let replace = || {
            conflicting_active_mod_paths(
                &fixture.mods_dir,
                &staged,
                &final_path,
                "fabric",
                "1.21.1",
                Some(&project),
            )
            .unwrap()
            .1
        };
        for version in [
            crate::mod_update::UPDATE_CACHE_VERSION,
            crate::mod_update::UPDATE_CACHE_VERSION - 1,
        ] {
            cache["version"] = serde_json::json!(version);
            std::fs::write(&cache_path, cache.to_string()).unwrap();
            assert_eq!(test_conflict_paths(&replace()), vec![old.clone()]);
        }
        let dependencies = super::InstalledDependencyIndex::load(
            &fixture.game_root,
            "instance",
            &fixture.mods_dir,
            "fabric",
        );
        assert!(dependencies.has_project("mr", "PROJECT-ABC"));
        assert!(!dependencies.has_project("cf", "123"));
        let aliased_project = super::ReplacementProject {
            source: "cf",
            project_id: "123",
            ..project
        };
        let (_, aliased_conflicts) = conflicting_active_mod_paths(
            &fixture.mods_dir,
            &staged,
            &final_path,
            "fabric",
            "1.21.1",
            Some(&aliased_project),
        )
        .unwrap();
        assert!(!test_conflict_paths(&aliased_conflicts).contains(&old));
        write_fabric_mod_jar(&old, "old_id", "3");
        assert!(replace().is_empty());
    }

    #[test]
    fn 共享内嵌库和别名的不同_mod_不会互相替换() {
        let root = test_file("shared-embedded-library");
        std::fs::create_dir_all(&root).unwrap();
        let old_path = root.join("a.jar");
        let nested_path = root.join("library.bin");
        let staged_path = root.join("b.part");
        let final_path = root.join("b.jar");
        write_fabric_mod_jar(&nested_path, "shared_library", "1.0.0");
        let nested = std::fs::read(&nested_path).unwrap();
        std::fs::remove_file(&nested_path).unwrap();
        for (path, id) in [(&old_path, "mod_a"), (&staged_path, "mod_b")] {
            let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
            writer
                .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer
                .write_all(
                    serde_json::json!({
                        "schemaVersion": 1, "id": id, "version": "99.0.0", "provides": ["shared_alias"],
                        "jars": [{"file": "META-INF/jars/library.jar"}]
                    })
                    .to_string()
                    .as_bytes(),
                )
                .unwrap();
            writer
                .start_file(
                    "META-INF/jars/library.jar",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            writer.write_all(&nested).unwrap();
            writer.finish().unwrap();
        }
        let provided = crate::mod_analyzer::read_mod_ids_from_file(&staged_path, "fabric").unwrap();
        assert!(provided.contains("shared_library") && provided.contains("shared_alias"));
        let primary = crate::mod_analyzer::read_primary_mod_ids_from_file(&staged_path).unwrap();
        assert_eq!(
            primary,
            std::collections::HashSet::from(["mod_b".to_string()])
        );
        let (active_primary, conflicts) = conflicting_active_mod_paths(
            &root,
            &staged_path,
            &final_path,
            "fabric",
            "1.21.1",
            None,
        )
        .unwrap();
        assert_eq!(active_primary, primary);
        assert!(conflicts.is_empty());
        let mut transaction = ModDownloadTransaction::default();
        transaction.record(staged_path.clone());
        replace_staged_mod(
            &staged_path,
            &final_path,
            &conflicts,
            None,
            &mut transaction,
        )
        .unwrap();
        transaction.commit().unwrap();
        assert!(old_path.exists() && final_path.exists());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线安装新版本会事务替换同_mod_id_旧版() {
        let root = test_file("safe-mod-replace");
        std::fs::create_dir_all(&root).unwrap();
        let old_path = root.join("old.jar");
        let staged_path = root.join("new.part");
        let final_path = root.join("new.jar");
        write_fabric_mod_jar(&old_path, "same_mod", "1.0.0");
        write_fabric_mod_jar(&staged_path, "same_mod", "2.0.0");

        let (_, conflicts) = conflicting_active_mod_paths(
            &root,
            &staged_path,
            &final_path,
            "fabric",
            "1.21.1",
            None,
        )
        .unwrap();
        assert_eq!(test_conflict_paths(&conflicts), vec![old_path.clone()]);

        let mut transaction = ModDownloadTransaction::default();
        transaction.record(staged_path.clone());
        replace_staged_mod(
            &staged_path,
            &final_path,
            &conflicts,
            None,
            &mut transaction,
        )
        .unwrap();
        transaction.commit().unwrap();

        assert!(!old_path.exists());
        assert!(final_path.exists());
        assert_eq!(
            crate::mod_analyzer::read_mod_ids_from_file(&final_path, "fabric").unwrap(),
            std::collections::HashSet::from(["same_mod".to_string()])
        );
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_大小写别名重装保留自身并只清理真实旧版() {
        for (stored_name, requested_name) in
            [("Example.jar", "example.jar"), ("Äpfel.jar", "äpfel.jar")]
        {
            let fixture = DependencyFixture::new();
            let current = fixture.write_mod(stored_name, "same_mod", "2.0.0");
            let original = std::fs::read(&current).unwrap();
            let current_sha1 = crate::downloader::fs::hash_file_sha1(&current).unwrap();
            let old = fixture.write_mod("Old.jar", "same_mod", "1.0.0");
            let old_sha1 = crate::downloader::fs::hash_file_sha1(&old).unwrap();
            let cache_dir = fixture.game_root.join("launcher-data/mod-update-cache");
            std::fs::create_dir_all(&cache_dir).unwrap();
            std::fs::write(
                cache_dir.join("instance.json"),
                serde_json::json!({"files": {
                    "current": {"fileName": requested_name, "sha1": current_sha1,
                        "modrinthProjectId": "project"},
                    "old": {"fileName": "old.jar", "sha1": old_sha1,
                        "modrinthProjectId": "project"}
                }})
                .to_string(),
            )
            .unwrap();
            let mut transaction = ModDownloadTransaction::for_instance(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            );
            let (_, downloaded) = super::download_mod_with_safe_replacement(
                fixture.root.to_str().unwrap(),
                "instance",
                &[],
                requested_name,
                None,
                &ExpectedDownloadFile {
                    size: None,
                    sha1: Some(current_sha1),
                },
                "fabric",
                "1.21.1",
                "mr",
                "project",
                "version-2",
                &mut transaction,
            )
            .unwrap();
            assert!(!downloaded);
            assert_eq!(std::fs::read(&current).unwrap(), original);
            assert_eq!(transaction.replaced_files.len(), 1);
            assert!(!old.exists());
            let validation = transaction.validate_dependencies("fabric", "1.21.1", &Default::default());
            finish_mod_download(validation, &mut transaction, "").unwrap();
            assert_eq!(std::fs::read(&current).unwrap(), original);
            assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 1);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_新版本替换对缓存和目录枚举的文件别名只备份一次() {
        let fixture = DependencyFixture::new();
        let old = fixture.write_mod("Äpi.jar", "same_mod", "1.0.0");
        let staged = fixture.write_mod("new.part", "same_mod", "2.0.0");
        let expected = std::fs::read(&staged).unwrap();
        let target = fixture.mods_dir.join("new.jar");
        let mut transaction =
            ModDownloadTransaction::for_instance(&fixture.game_root, "instance", &fixture.mods_dir);
        replace_staged_mod(
            &staged,
            &target,
            &[identify_for_test(&old), identify_for_test(&fixture.mods_dir.join("äpi.jar"))],
            None,
            &mut transaction,
        )
        .unwrap();
        assert_eq!(transaction.replaced_files.len(), 1);
        transaction.commit().unwrap();
        assert!(!old.exists());
        assert_eq!(std::fs::read(&target).unwrap(), expected);
        assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 1);
    }

    #[test]
    fn 在线提交拒绝缺失或被改写的目标并保留旧版备份() {
        for reused in [false, true] {
            for removed in [false, true] {
                let fixture = DependencyFixture::new();
                let old = fixture.write_mod("old.jar", "same_mod", "1.0.0");
                let original = std::fs::read(&old).unwrap();
                let target = fixture.mods_dir.join("current.jar");
                let mut transaction = ModDownloadTransaction::for_instance(
                    &fixture.game_root,
                    "instance",
                    &fixture.mods_dir,
                );
                if reused {
                    write_fabric_mod_jar(&target, "same_mod", "2.0.0");
                    let sha1 = crate::downloader::fs::hash_file_sha1(&target).unwrap();
                    super::download_mod_with_safe_replacement(
                        fixture.root.to_str().unwrap(),
                        "instance",
                        &[],
                        "current.jar",
                        None,
                        &ExpectedDownloadFile {
                            size: None,
                            sha1: Some(sha1),
                        },
                        "fabric",
                        "1.21.1",
                        "mr",
                        "project",
                        "version-2",
                        &mut transaction,
                    )
                    .unwrap();
                } else {
                    let staged = fixture.write_mod("new.part", "same_mod", "2.0.0");
                    replace_staged_mod(
                        &staged,
                        &target,
                        &[identify_for_test(&old)],
                        None,
                        &mut transaction,
                    )
                    .unwrap();
                }
                let target_bytes = std::fs::read(&target).unwrap();
                let backup = transaction.replaced_files[0].1.clone();
                if removed {
                    std::fs::remove_file(&target).unwrap();
                } else {
                    std::fs::write(&target, b"external change").unwrap();
                }
                let error = transaction.commit().unwrap_err();
                assert!(error.contains("提交前"), "{error}");
                assert!(!transaction.finished);
                assert_eq!(std::fs::read(&backup).unwrap(), original);
                if !reused && !removed {
                    assert!(transaction.rollback().is_err());
                    assert_eq!(std::fs::read(&target).unwrap(), b"external change");
                    assert_eq!(std::fs::read(&backup).unwrap(), original);
                    std::fs::write(&target, &target_bytes).unwrap();
                    crate::mod_update::recover_uncommitted_mod_update_transaction(
                        &fixture.game_root,
                        "instance",
                        &fixture.mods_dir,
                    )
                    .unwrap();
                } else {
                    transaction.rollback().unwrap();
                }
                assert_eq!(std::fs::read(&old).unwrap(), original);
                assert_eq!(target.exists(), reused && !removed);
            }
        }
    }

    #[test]
    fn 在线提交保留后来换到备份位置的同内容文件() {
        let fixture = DependencyFixture::new();
        let old = fixture.write_mod("old.jar", "same_mod", "1.0.0");
        let original = std::fs::read(&old).unwrap();
        let staged = fixture.write_mod("new.part", "same_mod", "2.0.0");
        let target = fixture.mods_dir.join("current.jar");
        let mut transaction = ModDownloadTransaction::for_instance(
            &fixture.game_root, "instance", &fixture.mods_dir,
        );
        replace_staged_mod(&staged, &target, &[identify_for_test(&old)], None, &mut transaction).unwrap();
        let backup = &transaction.replaced_files[0].1.clone();
        let moved_backup = fixture.mods_dir.join("移出的原文件");
        std::fs::rename(backup, &moved_backup).unwrap();
        std::fs::write(backup, &original).unwrap();
        let expected = std::fs::read(&target).unwrap();
        transaction.commit().unwrap();
        assert!(transaction.warnings.join("\n").contains("已保留回档记录"));
        assert_eq!(std::fs::read(backup).unwrap(), original);
        assert_eq!(std::fs::read(moved_backup).unwrap(), original);
        transaction.rollback().unwrap();
        assert_eq!(std::fs::read(target).unwrap(), expected);
    }

    #[test]
    fn 在线连续替换提交只校验最后有效文件() {
        for same_name in [false, true] {
            let fixture = DependencyFixture::new();
            let old = fixture.write_mod("old.jar", "same_mod", "1.0.0");
            let mut transaction = ModDownloadTransaction::for_instance(
                &fixture.game_root,
                "instance",
                &fixture.mods_dir,
            );
            let second = fixture.write_mod("second.part", "same_mod", "2.0.0");
            let middle = fixture.mods_dir.join("second.jar");
            replace_staged_mod(
                &second,
                &middle,
                &[identify_for_test(&old)],
                None,
                &mut transaction,
            )
            .unwrap();
            let third = fixture.write_mod("third.part", "same_mod", "3.0.0");
            let expected = std::fs::read(&third).unwrap();
            let target = if same_name {
                middle.clone()
            } else {
                fixture.mods_dir.join("third.jar")
            };
            replace_staged_mod(
                &third,
                &target,
                &[identify_for_test(&middle)],
                None,
                &mut transaction,
            )
            .unwrap();
            assert_eq!(transaction.expected_content_files.len(), 1);
            transaction.commit().unwrap();
            assert_eq!(std::fs::read(target).unwrap(), expected);
            assert_eq!(std::fs::read_dir(&fixture.mods_dir).unwrap().count(), 1);
        }
    }

    #[test]
    fn 在线提交校验后仍响应取消并恢复旧版() {
        let fixture = DependencyFixture::new();
        let old = fixture.write_mod("old.jar", "same_mod", "1.0.0");
        let original = std::fs::read(&old).unwrap();
        let staged = fixture.write_mod("new.part", "same_mod", "2.0.0");
        let target = fixture.mods_dir.join("new.jar");
        let mut transaction =
            ModDownloadTransaction::for_instance(&fixture.game_root, "instance", &fixture.mods_dir);
        replace_staged_mod(
            &staged,
            &target,
            &[identify_for_test(&old)],
            None,
            &mut transaction,
        )
        .unwrap();
        let cancel_name = format!("commit-cancel-{}", fixture.root.display());
        let _cancel_guard = OnlineModCancelGuard::register(&cancel_name, None, None).unwrap();
        crate::instance::cancel_install_task(&cancel_name).unwrap();
        assert_eq!(
            transaction
                .commit_with_cancel(Some(&cancel_name))
                .unwrap_err(),
            "用户取消下载"
        );
        assert!(!transaction.finished);
        transaction.rollback().unwrap();
        assert_eq!(std::fs::read(old).unwrap(), original);
        assert!(!target.exists());
    }

    #[test]
    fn 在线_mod_发送提交进度时已关闭取消入口() {
        let cancel_name = format!("online-commit-progress-{:032x}", rand::random::<u128>());
        let _cancel_guard = OnlineModCancelGuard::register(&cancel_name, None, None).unwrap();
        let mut transaction = ModDownloadTransaction::default();
        transaction
            .commit_with_progress(Some(&cancel_name), || {
                let error = crate::instance::cancel_install_task(&cancel_name).unwrap_err();
                assert!(error.contains("提交"));
            })
            .unwrap();
        assert!(transaction.finished);
    }

    #[test]
    fn 合法分隔符不同的_mod_id_不会被误删() {
        let root = test_file("mod-id-separators");
        std::fs::create_dir_all(&root).unwrap();
        let staged_path = root.join("new.part");
        let final_path = root.join("new.jar");
        let same_id = root.join("same.jar");
        let underscore_id = root.join("underscore.jar");
        let compact_id = root.join("compact.jar");
        write_fabric_mod_jar(&staged_path, "foo-bar", "2.0.0");
        write_fabric_mod_jar(&same_id, "foo-bar", "1.0.0");
        write_fabric_mod_jar(&underscore_id, "foo_bar", "1.0.0");
        write_fabric_mod_jar(&compact_id, "foobar", "1.0.0");

        let (_, conflicts) = conflicting_active_mod_paths(
            &root,
            &staged_path,
            &final_path,
            "fabric",
            "1.21.1",
            None,
        )
        .unwrap();

        assert_eq!(test_conflict_paths(&conflicts), vec![same_id]);
        assert!(underscore_id.exists());
        assert!(compact_id.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 原错误会保留回滚失败详情() {
        let root = test_file("rollback-error-detail");
        std::fs::create_dir_all(&root).unwrap();
        let mut transaction = ModDownloadTransaction::default();
        transaction.record(root.clone());

        let error = finish_mod_download::<()>(Err("原始失败".to_string()), &mut transaction, "")
            .unwrap_err();

        assert!(error.contains("原始失败"));
        assert!(error.contains("自动回滚失败"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 在线_mod_替换失败路径会恢复旧版() {
        let root = test_file("rollback-mod-replace");
        std::fs::create_dir_all(&root).unwrap();
        let old_path = root.join("old.jar");
        let staged_path = root.join("new.part");
        let final_path = root.join("new.jar");
        write_fabric_mod_jar(&old_path, "same_mod", "1.0.0");
        write_fabric_mod_jar(&staged_path, "same_mod", "2.0.0");

        {
            let mut transaction = ModDownloadTransaction::default();
            transaction.record(staged_path.clone());
            replace_staged_mod(
                &staged_path,
                &final_path,
                &[identify_for_test(&old_path)],
                None,
                &mut transaction,
            )
            .unwrap();
        }

        assert!(old_path.exists());
        assert!(!final_path.exists());
        assert_eq!(
            crate::mod_analyzer::read_mod_ids_from_file(&old_path, "fabric").unwrap(),
            std::collections::HashSet::from(["same_mod".to_string()])
        );
        std::fs::remove_dir_all(root).unwrap();
    }

}
