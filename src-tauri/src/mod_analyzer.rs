use crate::downloader::fs::ensure_managed_path_safe;
use crate::instance::{resolve_game_dir, safe_path_name, version_dir};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const META_CACHE_DIR: &str = "launcher-data";
const META_CACHE_SUBDIR: &str = "mod-meta-cache";
const META_CACHE_VERSION: u32 = 28;
static META_CACHE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_MOD_JAR_SIZE: u64 = 1024 * 1024 * 1024;
const MAX_MOD_ARCHIVE_ENTRIES: usize = 20_000;
const MAX_RUNTIME_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_MOD_ARCHIVE_TOTAL_SIZE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_MOD_METADATA_SIZE: u64 = 8 * 1024 * 1024;
const MAX_EMBEDDED_JAR_SIZE: u64 = 256 * 1024 * 1024;
const MAX_EMBEDDED_JAR_DEPTH: usize = 8;
const MAX_MOD_TASK_ARCHIVE_ENTRIES: usize = 500_000;
const MAX_MOD_TASK_ARCHIVE_TOTAL_SIZE: u64 = 16 * 1024 * 1024 * 1024;
const MAX_MOD_TASK_EMBEDDED_JARS: usize = 256;

/// 顶层与内嵌 JAR 共用诊断预算，避免拆包绕过上限。
#[derive(Clone)]
struct ModArchiveBudget {
    archive_entries: usize,
    expanded_size: u64,
    embedded_jars: usize,
    max_archive_entries: usize,
    max_expanded_size: u64,
    max_embedded_jars: usize,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModArchiveUsage {
    archive_entries: usize,
    expanded_size: u64,
    embedded_jars: usize,
}

impl Default for ModArchiveBudget {
    fn default() -> Self {
        Self::new(
            MAX_MOD_TASK_ARCHIVE_ENTRIES,
            MAX_MOD_TASK_ARCHIVE_TOTAL_SIZE,
            MAX_MOD_TASK_EMBEDDED_JARS,
        )
    }
}

impl ModArchiveBudget {
    fn exceeds_limits(&self) -> bool {
        self.archive_entries > self.max_archive_entries
            || self.expanded_size > self.max_expanded_size
            || self.embedded_jars > self.max_embedded_jars
    }

    fn usage(&self) -> ModArchiveUsage {
        ModArchiveUsage {
            archive_entries: self.archive_entries,
            expanded_size: self.expanded_size,
            embedded_jars: self.embedded_jars,
        }
    }

    fn usage_since(&self, before: ModArchiveUsage) -> ModArchiveUsage {
        ModArchiveUsage {
            archive_entries: self.archive_entries - before.archive_entries,
            expanded_size: self.expanded_size - before.expanded_size,
            embedded_jars: self.embedded_jars - before.embedded_jars,
        }
    }

    fn try_reuse_usage(&mut self, usage: ModArchiveUsage) -> bool {
        let updated = Self {
            archive_entries: self.archive_entries.saturating_add(usage.archive_entries),
            expanded_size: self.expanded_size.saturating_add(usage.expanded_size),
            embedded_jars: self.embedded_jars.saturating_add(usage.embedded_jars),
            ..self.clone()
        };
        if updated.exceeds_limits() {
            return false;
        }
        *self = updated;
        true
    }

    fn remove_usage(&mut self, usage: ModArchiveUsage) -> Result<(), String> {
        self.archive_entries = self
            .archive_entries
            .checked_sub(usage.archive_entries)
            .ok_or("Mod 压缩条目预算统计不一致")?;
        self.expanded_size = self
            .expanded_size
            .checked_sub(usage.expanded_size)
            .ok_or("Mod 展开大小预算统计不一致")?;
        self.embedded_jars = self
            .embedded_jars
            .checked_sub(usage.embedded_jars)
            .ok_or("Mod 内嵌 JAR 预算统计不一致")?;
        Ok(())
    }

    fn new(max_archive_entries: usize, max_expanded_size: u64, max_embedded_jars: usize) -> Self {
        Self {
            archive_entries: 0,
            expanded_size: 0,
            embedded_jars: 0,
            max_archive_entries,
            max_expanded_size,
            max_embedded_jars,
        }
    }

    fn record_archive<R: Read + Seek>(
        &mut self,
        archive: &mut zip::ZipArchive<R>,
    ) -> Result<(), String> {
        if archive.len() > MAX_MOD_ARCHIVE_ENTRIES {
            return Err(format!(
                "Mod 压缩条目超过检测限制: {} > {}",
                archive.len(),
                MAX_MOD_ARCHIVE_ENTRIES
            ));
        }
        self.archive_entries = self
            .archive_entries
            .checked_add(archive.len())
            .ok_or_else(|| "Mod 累计压缩条目数量溢出".to_string())?;
        if self.archive_entries > self.max_archive_entries {
            return Err(format!(
                "Mod 累计压缩条目超过检测限制: {} > {}",
                self.archive_entries, self.max_archive_entries
            ));
        }

        let mut archive_size = 0u64;
        for index in 0..archive.len() {
            let entry = archive
                .by_index(index)
                .map_err(|e| format!("读取 Mod 压缩条目失败: {}", e))?;
            archive_size = archive_size
                .checked_add(entry.size())
                .ok_or_else(|| "Mod 展开大小溢出".to_string())?;
            if archive_size > MAX_MOD_ARCHIVE_TOTAL_SIZE {
                return Err(format!(
                    "Mod 总展开大小超过检测限制: {} bytes",
                    archive_size
                ));
            }
        }
        self.expanded_size = self
            .expanded_size
            .checked_add(archive_size)
            .ok_or_else(|| "Mod 累计展开大小溢出".to_string())?;
        if self.expanded_size > self.max_expanded_size {
            return Err(format!(
                "Mod 累计展开大小超过检测限制: {} > {} bytes",
                self.expanded_size, self.max_expanded_size
            ));
        }
        Ok(())
    }

    fn record_embedded_jar(&mut self) -> Result<(), String> {
        self.embedded_jars = self
            .embedded_jars
            .checked_add(1)
            .ok_or_else(|| "内嵌 JAR 累计数量溢出".to_string())?;
        if self.embedded_jars > self.max_embedded_jars {
            return Err(format!(
                "内嵌 JAR 累计数量超过检测限制: {} > {}",
                self.embedded_jars, self.max_embedded_jars
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ModMetadata {
    file: String,
    mod_id: String,
    name: String,
    version: String,
    loader: String,
    #[serde(default)]
    server_only: bool,
    #[serde(default)]
    provides: Vec<String>,
    #[serde(default)]
    provided_versions: HashMap<String, Vec<String>>,
    dependencies: Vec<DependencyRequirement>,
    #[serde(default)]
    embedded_mods: Vec<ModMetadata>,
    #[serde(default)]
    jarjar: Option<JarJarMetadata>,
    #[serde(default)]
    rules: LoaderRules,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct LoaderRules {
    group: String,
    load_type: String,
    instance_loader: String,
    fabric_schema: u64,
    breaks: Vec<DependencyRequirement>,
    #[serde(default)]
    discouraged: Vec<DependencyRequirement>,
    library_only: bool,
    environment_disabled: HashMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct JarJarMetadata {
    identifier: String,
    artifact_version: String,
    version_req: String,
    path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DependencyRequirement {
    mod_id: String,
    version_req: String,
    required: bool,
    #[serde(default)]
    alternatives: Option<Vec<DependencyRequirement>>,
    #[serde(default)]
    unless: Option<Box<DependencyRequirement>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModMetaCache {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    files: HashMap<String, CachedModFile>,
}

impl Default for ModMetaCache {
    fn default() -> Self {
        Self {
            version: META_CACHE_VERSION,
            files: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedModFile {
    path: String,
    size: u64,
    modified_time: u64,
    #[serde(default)]
    content_sha1: String,
    #[serde(default)]
    loader: String,
    mods: Vec<ModMetadata>,
    archive_usage: ModArchiveUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parse_error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeResult {
    scanned_files: usize,
    parsed_mods: usize,
    issue_count: usize,
    duplicates: Vec<DuplicateIssue>,
    missing_dependencies: Vec<MissingDependencyIssue>,
    loader_mismatches: Vec<LoaderMismatchIssue>,
    warnings: Vec<AnalyzeWarning>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateIssue {
    mod_id: String,
    name: String,
    files: Vec<DuplicateFile>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateFile {
    file: String,
    version: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingDependencyIssue {
    file: String,
    mod_id: String,
    mod_name: String,
    dependency_id: String,
    version_req: String,
    #[serde(skip)]
    requirement: Option<DependencyRequirement>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderMismatchIssue {
    file: String,
    mod_id: String,
    mod_name: String,
    mod_loader: String,
    instance_loader: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeWarning {
    file: String,
    message: String,
}

#[tauri::command]
pub async fn analyze_instance_mods(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
    java_path: Option<String>,
) -> Result<AnalyzeResult, String> {
    tokio::task::spawn_blocking(move || {
        analyze_instance_mods_blocking(
            &game_dir, &name, &expected_instance_identity, java_path.as_deref(),
        )
    })
    .await
    .map_err(|e| format!("检测任务失败: {}", e))?
}

pub(crate) fn spawn_cache_downloaded_mods(
    game_dir: String,
    name: String,
    loader: String,
    rel_paths: Vec<String>,
    expected_instance: Option<crate::mod_update::InstanceDirectoryIdentity>,
) -> Result<(), String> {
    if rel_paths.is_empty() {
        return Ok(());
    }
    std::thread::Builder::new().spawn(move || {
        let mut seen = HashSet::new();
        let mut archive_budget = ModArchiveBudget::default();
        for rel_path in rel_paths {
            let normalized = normalize_rel_path(&rel_path);
            if !seen.insert(normalized.clone()) {
                continue;
            }
            if let Err(err) = cache_single_downloaded_mod(
                &game_dir,
                &name,
                &loader,
                &normalized,
                &mut archive_budget,
                expected_instance.as_ref(),
            ) {
                eprintln!("[mod_analyzer] 后台解析失败 {}: {}", normalized, err);
            }
        }
    })
    .map_err(|error| format!("后台 Mod 缓存任务未能启动: {error}"))?;
    Ok(())
}

fn analyze_instance_mods_blocking(
    game_dir: &str,
    name: &str,
    expected_instance_identity: &str,
    java_path: Option<&str>,
) -> Result<AnalyzeResult, String> {
    let java = probe_mod_java_runtime(game_dir, java_path);
    let mutation_lock = crate::mod_manager::mod_mutation_lock(game_dir, name)?;
    let _mutation_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    let safe_name = safe_path_name(name, "版本名")?;
    let game_root = resolve_game_dir(game_dir);
    let instance_dir = version_dir(&game_root, &safe_name);
    crate::mod_update::require_published_instance_token(&instance_dir, expected_instance_identity)?;
    let verify_instance = || {
        crate::mod_update::require_instance_directory_token(&instance_dir, expected_instance_identity)
    };
    let mods_dir = instance_dir.join("mods");
    // 诊断和列表读取共用事务恢复，防止把上次中断的替换状态当成缺失依赖。
    let recovery = crate::mod_update::recover_mod_update_transaction_for_read(
        &game_root, &safe_name, &mods_dir, false,
    )?;
    verify_instance()?;
    let mut warnings: Vec<_> = recovery
        .source_warning
        .into_iter()
        .map(|message| AnalyzeWarning {
            file: "Mod 来源缓存".to_string(),
            message,
        })
        .collect();
    if !mods_dir.exists() {
        return Ok(AnalyzeResult {
            issue_count: warnings.len(),
            warnings,
            ..empty_result()
        });
    }
    if !mods_dir.is_dir() {
        return Err(format!("Mod 目录不是文件夹: {}", mods_dir.display()));
    }

    let runtime = crate::instance::load_merged_version_json(&game_root, &safe_name)?;
    let mc_version = crate::instance::infer_mc_version(&runtime.json);
    let (loader, _) = crate::instance::detect_loader(&runtime.json, &safe_name);
    let (mc_version, loader) = (mc_version.as_str(), loader.as_str());
    let metadata_loader = analysis_loader_context(loader, mc_version);
    let mut cache = load_meta_cache(&game_root, &safe_name);
    let mut cache_changed = false;
    let mut scanned_files = 0usize;
    let mut mods = Vec::new();
    let mut current_paths = HashSet::new();
    let (mut jars, file_warnings) =
        scan_mod_archives(&mods_dir, instance_accepts_legacy_forge_zip(&game_root, &safe_name))?;
    warnings.extend(file_warnings);
    let mut archive_budget = ModArchiveBudget::default();
    jars.sort();

    for path in jars {
        scanned_files += 1;
        let file_name = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let rel_path = format!("mods/{}", file_name);
        current_paths.insert(rel_path.clone());

        match read_mod_metadata_with_cache(
            &path,
            &rel_path,
            metadata_loader,
            &mut cache,
            &mut cache_changed,
            &mut archive_budget,
        ) {
            Ok(mut parsed) if !parsed.is_empty() => mods.append(&mut parsed),
            Ok(_) if is_zip_archive_name(&file_name) || should_ignore_unidentified_file(&path, loader) => {}
            Ok(_) => warnings.push(AnalyzeWarning {
                file: file_name,
                message: "没有识别到 Mod 元数据".to_string(),
            }),
            Err(message) => warnings.push(AnalyzeWarning {
                file: file_name,
                message,
            }),
        }
    }

    let before_len = cache.files.len();
    cache.files.retain(|rel, _| current_paths.contains(rel));
    if cache.files.len() != before_len {
        cache_changed = true;
    }
    if cache_changed {
        verify_instance()?;
        if let Err(error) = save_meta_cache(&game_root, &safe_name, &cache) {
            warnings.push(AnalyzeWarning {
                file: "Mod 分析缓存".to_string(),
                message: format!("本次诊断已生成，缓存保存失败: {error}"),
            });
        }
    }

    let active_mods = select_active_metadata(&mods, metadata_loader);
    let duplicates = detect_duplicates(&active_mods);
    let runtime_versions = java.versions(&game_root, &safe_name, mc_version, loader);
    let missing_dependencies = detect_missing_dependencies(&active_mods, &runtime_versions);
    warnings.extend(discouraged_dependency_warnings(
        &active_mods,
        &runtime_versions,
    ));
    let loader_mismatches = detect_loader_mismatches(&mods, metadata_loader);
    if java.info.is_none()
        && active_mods.iter().any(|item| {
            item.dependencies.iter().any(|dependency| {
                dependency.required && normalize_mod_id(&dependency.mod_id) == "java"
            })
        })
    {
        warnings.push(AnalyzeWarning {
            file: "Java 运行环境".to_string(),
            message: "无法确定当前启动配置实际使用的 Java 版本，已跳过 Java 依赖兼容性检查"
                .to_string(),
        });
    }
    let issue_count =
        duplicates.len() + missing_dependencies.len() + loader_mismatches.len() + warnings.len();

    verify_instance()?;
    Ok(AnalyzeResult {
        scanned_files,
        parsed_mods: mods.len(),
        issue_count,
        duplicates,
        missing_dependencies,
        loader_mismatches,
        warnings,
    })
}

fn empty_result() -> AnalyzeResult {
    AnalyzeResult {
        scanned_files: 0,
        parsed_mods: 0,
        issue_count: 0,
        duplicates: Vec::new(),
        missing_dependencies: Vec::new(),
        loader_mismatches: Vec::new(),
        warnings: Vec::new(),
    }
}

fn cache_single_downloaded_mod(
    game_dir: &str,
    name: &str,
    loader: &str,
    rel_path: &str,
    archive_budget: &mut ModArchiveBudget,
    expected_instance: Option<&crate::mod_update::InstanceDirectoryIdentity>,
) -> Result<(), String> {
    let mutation_lock = crate::mod_manager::mod_mutation_lock(game_dir, name)?;
    let _mutation_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    let safe_name = safe_path_name(name, "版本名")?;
    let rel_path = normalize_rel_path(rel_path);
    let game_root = resolve_game_dir(game_dir);
    let instance_dir = version_dir(&game_root, &safe_name);
    if let Some(expected_instance) = expected_instance {
        if crate::mod_update::instance_directory_identity(&instance_dir)?.as_ref()
            != Some(expected_instance)
        {
            return Ok(());
        }
    }
    if !rel_path.starts_with("mods/") || !is_mod_archive_name(&rel_path, instance_accepts_legacy_forge_zip(&game_root, &safe_name)) {
        return Ok(());
    }

    let file_path = instance_dir.join(&rel_path);
    if !file_path.is_file() {
        return Ok(());
    }

    let mut cache = load_meta_cache(&game_root, &safe_name);
    let mut cache_changed = false;
    let _ = read_mod_metadata_with_cache(
        &file_path,
        &rel_path,
        loader,
        &mut cache,
        &mut cache_changed,
        archive_budget,
    );
    if cache_changed {
        save_meta_cache(&game_root, &safe_name, &cache)?;
    }
    Ok(())
}

pub(crate) fn legacy_forge_accepts_zip(loader: &str, mc_version: &str) -> bool {
    let mut parts = mc_version.trim().split('.');
    loader.trim().eq_ignore_ascii_case("forge")
        && parts.next() == Some("1")
        && parts.next().and_then(|part| part.parse::<u32>().ok()).is_some_and(|minor| minor <= 12)
        && parts.all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(crate) fn instance_accepts_legacy_forge_zip(game_root: &Path, name: &str) -> bool {
    let Ok(version) = crate::instance::load_merged_version_json(game_root, name) else {
        return false;
    };
    let json = &version.json;
    let (loader, _) = crate::instance::detect_loader(json, name);
    let explicit = json["clientVersion"].as_str().or_else(|| json["mcVersion"].as_str());
    let forge_base = json["libraries"].as_array().into_iter().flatten().find_map(|entry| {
        entry["name"].as_str()?.strip_prefix("net.minecraftforge:forge:")?.split_once('-').map(|(mc, _)| mc)
    });
    explicit.or(forge_base).or_else(|| json["id"].as_str())
        .is_some_and(|mc| legacy_forge_accepts_zip(&loader, mc))
}

pub(crate) fn is_mod_archive_name(file_name: &str, allow_zip: bool) -> bool {
    file_name.rsplit_once('.').is_some_and(|(_, extension)| {
        extension.eq_ignore_ascii_case("jar") || (allow_zip && extension.eq_ignore_ascii_case("zip"))
    })
}

pub(crate) fn is_zip_archive_name(file_name: &str) -> bool {
    file_name.rsplit_once('.').is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("zip"))
}

pub(crate) fn is_legacy_forge_zip_mod(path: &Path) -> Result<bool, String> {
    let file = crate::downloader::fs::open_stable_read(path)?;
    is_opened_legacy_forge_zip_mod(&file)
}

pub(crate) fn is_opened_legacy_forge_zip_mod(file: &std::fs::File) -> Result<bool, String> {
    let mut archive = open_mod_archive_from_file(file, &mut ModArchiveBudget::default())?;
    let declared = ["mcmod.info", "META-INF/mcmod.info"].into_iter().try_fold(false, |found, name| {
        let metadata = read_zip_text(&mut archive, name)?;
        Ok::<_, String>(found || metadata.as_deref().is_some_and(|text| {
            parse_mcmod_info("", text).is_ok_and(|mods| !mods.is_empty())
        }))
    })?;
    let attributes = read_zip_text(&mut archive, "META-INF/MANIFEST.MF")?
        .map(|manifest| manifest_main_attributes(&manifest)).unwrap_or_default();
    let plugin_classes = ["fmlcoreplugin", "tweakclass"].into_iter().filter_map(|key| {
        attributes.get(key).map(|class| format!("{}.class", class.replace('.', "/")))
    }).collect::<Vec<_>>();

    // 旧版 FML ZIP 必须含字节码，描述文件或资源包不能替换 Mod。
    let mut remaining = 8 * 1024 * 1024u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        if !entry.name().ends_with(".class") {
            continue;
        }
        let plugin = plugin_classes.iter().any(|name| name == entry.name());
        let protocol_bytes = if declared || plugin { 4 } else { remaining.min(64 * 1024) };
        let mut bytes = Vec::new();
        (&mut entry).take(protocol_bytes).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
        remaining = remaining.saturating_sub(bytes.len() as u64);
        if bytes.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE]) && (declared || plugin || [
            b"Lcpw/mods/fml/common/Mod;".as_slice(),
            b"Lnet/minecraftforge/fml/common/Mod;".as_slice(),
        ].into_iter().any(|marker| bytes.windows(marker.len()).any(|chunk| chunk == marker))) {
            return Ok(true);
        }
        if remaining == 0 && !declared && plugin_classes.is_empty() {
            break;
        }
    }
    Ok(false)
}

pub(crate) fn is_plain_mod_file(entry: &std::fs::DirEntry) -> Result<bool, String> {
    let path = entry.path();
    crate::downloader::fs::ensure_managed_path_safe(&path)?;
    entry.file_type().map(|kind| kind.is_file())
        .map_err(|error| format!("读取 Mod 文件类型失败 {}: {error}", path.display()))
}

fn list_jar_files(mods_dir: &Path, allow_legacy_zip: bool) -> Result<Vec<PathBuf>, String> {
    let (paths, warnings) = scan_mod_archives(mods_dir, allow_legacy_zip)?;
    if let Some(first) = warnings.first() {
        return Err(format!("无法核对 {} 的依赖: {}", first.file, first.message));
    }
    Ok(paths)
}

fn scan_mod_archives(
    mods_dir: &Path,
    allow_legacy_zip: bool,
) -> Result<(Vec<PathBuf>, Vec<AnalyzeWarning>), String> {
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    for entry in std::fs::read_dir(mods_dir).map_err(|e| e.to_string())? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(AnalyzeWarning {
                    file: "mods".to_string(),
                    message: format!("读取 Mod 目录项失败: {error}"),
                });
                continue;
            }
        };
        let path = entry.path();
        let Some(file_name) = path
            .file_name()
            .and_then(|value| value.to_str())
        else {
            continue;
        };
        if !is_mod_archive_name(file_name, allow_legacy_zip) {
            continue;
        }
        let is_mod_file = is_plain_mod_file(&entry).and_then(|plain| {
            if plain && is_zip_archive_name(file_name) {
                is_legacy_forge_zip_mod(&path)
            } else {
                Ok(plain)
            }
        });
        match is_mod_file {
            Ok(true) => out.push(path),
            Ok(false) => {}
            Err(message) => warnings.push(AnalyzeWarning {
                file: file_name.to_string(),
                message,
            }),
        }
    }
    Ok((out, warnings))
}

fn mod_relative_name(path: &Path) -> Result<String, String> {
    path.file_name()
        .map(|name| format!("mods/{}", name.to_string_lossy()))
        .ok_or_else(|| "Mod 文件名无效".to_string())
}

fn parse_dependency_metadata(
    path: &Path,
    rel: &str,
    loader: &str,
    budget: &mut ModArchiveBudget,
) -> Result<Vec<ModMetadata>, String> {
    let metadata = parse_mod_jar_with_budget(path, rel, loader, budget)
        .map_err(|error| format!("无法校验 {} 的依赖：{}", rel, error))?;
    let rel = rel.strip_suffix(".disabled").unwrap_or(rel);
    if metadata.is_empty()
        && !should_ignore_unidentified_file(path, loader)
        && !(loader.eq_ignore_ascii_case("forge") && is_zip_archive_name(rel) && is_legacy_forge_zip_mod(path)?)
    {
        return Err(format!("无法校验 {} 的依赖：没有识别到 Mod 元数据", rel));
    }
    Ok(metadata)
}

pub(crate) fn validate_fabric_api_runtime(
    path: &Path,
    mc_version: &str,
    loader_version: &str,
    minecraft_jar: Option<&Path>,
) -> Result<(), String> {
    if mc_version.trim().is_empty() || loader_version.trim().is_empty() {
        return Err("无法校验 Fabric API：缺少 Minecraft 或 Fabric Loader 版本".to_string());
    }
    let metadata = parse_dependency_metadata(
        path,
        "Fabric API",
        "fabric",
        &mut ModArchiveBudget::default(),
    )?;
    let active = select_active_metadata(&metadata, "fabric");
    // 旧版 API 的主身份为 fabric；其他文件的 provides 或内嵌身份不能冒充 API 根包。
    if !active.iter().any(|item| {
        matches!(
            normalize_mod_id(&item.mod_id).as_str(),
            "fabric-api" | "fabric"
        ) && !item.version.trim().is_empty()
    }) {
        return Err("下载内容不是可用的 Fabric API".to_string());
    }
    let mut runtime = HashMap::new();
    insert_fabric_minecraft_version(&mut runtime, mc_version, minecraft_jar);
    insert_loader_runtime_aliases(&mut runtime, "fabric", loader_version);
    // 自动补装发生在 Java 选择前。Java 提供者存在，具体版本交由之后的运行环境验证。
    push_identity_version(&mut runtime, "java", "");
    let issues = detect_missing_dependencies(&active, &runtime);
    if issues.is_empty() {
        Ok(())
    } else {
        let details = issues
            .iter()
            .map(|issue| {
                format!(
                    "{} 需要 {} {}",
                    issue.mod_name, issue.dependency_id, issue.version_req
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        Err(format!("Fabric API 与所选运行环境不兼容：{}", details))
    }
}

#[derive(Clone)]
struct DependencyFileMetadata {
    metadata: Vec<ModMetadata>,
    usage: ModArchiveUsage,
}

fn parse_dependency_file(
    path: &Path,
    rel: &str,
    loader: &str,
    budget: &mut ModArchiveBudget,
    strict: bool,
) -> Result<DependencyFileMetadata, String> {
    let before = budget.usage();
    let metadata = match parse_dependency_metadata(path, rel, loader, budget) {
        Ok(metadata) => metadata,
        Err(error) if !strict && !budget.exceeds_limits() => {
            eprintln!("[mod_analyzer] 已跳过未变文件的依赖信息: {}", error);
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    // 记录整个顶层文件及其内嵌归档的实际开销，多描述符或无 Mod 身份也不能漏计。
    let usage = budget.usage_since(before);
    Ok(DependencyFileMetadata { metadata, usage })
}

fn remove_dependency_file(
    files: &mut HashMap<String, DependencyFileMetadata>,
    rel: &str,
    budget: &mut ModArchiveBudget,
) -> Result<(), String> {
    if let Some(file) = files.remove(rel) {
        budget.remove_usage(file.usage)?;
    }
    Ok(())
}

fn read_dependency_files(
    mods_dir: &Path,
    loader: &str,
    allow_legacy_zip: bool,
    budget: &mut ModArchiveBudget,
    strict_files: &HashSet<String>,
    mut unchanged_files: Option<&mut Vec<std::fs::File>>,
) -> Result<HashMap<String, DependencyFileMetadata>, String> {
    let mut files = HashMap::new();
    if !mods_dir.exists() {
        return Ok(files);
    }
    for path in list_jar_files(mods_dir, allow_legacy_zip)? {
        let rel = mod_relative_name(&path)?;
        let strict = strict_files.contains(&rel);
        if let Some(guards) = unchanged_files.as_deref_mut().filter(|_| !strict) {
            // 在线事务核验期间固定旧档。允许辨识得到的旧坏包，但不能跳过被占用的文件。
            let file = crate::downloader::fs::open_stable_read(&path)
                .map_err(|error| format!("无法核对已有 Mod {}，请关闭占用程序后重试: {error}", path.display()))?;
            guards.push(file);
        }
        let parsed = parse_dependency_file(&path, &rel, loader, budget, strict)?;
        files.insert(rel, parsed);
    }
    Ok(files)
}

#[derive(Default)]
pub(crate) struct ModJavaRuntime {
    arch: Option<&'static str>,
    info: Option<crate::java_detect::JavaInfo>,
}

impl ModJavaRuntime {
    fn versions(
        &self, game_root: &Path, name: &str, mc_version: &str, loader: &str,
    ) -> HashMap<String, Vec<String>> {
        let java_version = self.info.as_ref().map(|info| {
            if matches!(analysis_loader_context(loader, mc_version), "forge" | "neoforge" | LEGACY_NEOFORGE_CONTEXT) {
                info.version.clone()
            } else {
                info.major.to_string()
            }
        });
        detect_instance_runtime_versions_for_java(
            game_root, name, mc_version, loader, java_version.as_deref(), self.arch,
        )
    }
}

pub(crate) fn probe_mod_java_runtime(game_dir: &str, java_path: Option<&str>) -> ModJavaRuntime {
    // Java 探测可能等待超时，调用方应在取得 Mod 文件事务锁之前执行。
    let (arch, info) = java_path.map(str::trim).filter(|path| !path.is_empty())
        .map(|path| crate::java_detect::diagnostic_java_runtime(game_dir, Path::new(path)))
        .unwrap_or_default();
    ModJavaRuntime { arch, info: info.filter(|info| info.major > 0) }
}

/// 调用方持有实例 Mod 锁，提交前校验替换后的完整集合。
pub(crate) fn validate_mod_update_dependencies(
    game_root: &Path,
    safe_name: &str,
    loader: &str,
    mc_version: &str,
    replacements: &[(PathBuf, PathBuf, PathBuf)],
    java: &ModJavaRuntime,
) -> Result<(), String> {
    if replacements.is_empty() {
        return Ok(());
    }
    let safe_name = safe_path_name(safe_name, "版本名")?;
    let mods_dir = version_dir(game_root, &safe_name).join("mods");
    let mut budget = ModArchiveBudget::default();
    let allow_zip = legacy_forge_accepts_zip(loader, mc_version);
    let loader = analysis_loader_context(loader, mc_version);
    let replaced_names = replacements
        .iter()
        .map(|(old_path, _, _)| mod_relative_name(old_path))
        .collect::<Result<HashSet<_>, _>>()?;
    let mut files = read_dependency_files(&mods_dir, loader, allow_zip, &mut budget, &replaced_names, None)?;
    let before = select_active_metadata(
        &files
            .values()
            .flat_map(|file| file.metadata.iter())
            .cloned()
            .collect::<Vec<_>>(),
        loader,
    );
    let mut original_files = HashMap::new();
    for (old_path, _, target_path) in replacements {
        let old_rel = mod_relative_name(old_path)?;
        remove_dependency_file(&mut files, &old_rel, &mut budget)?;
        original_files.insert(mod_relative_name(target_path)?, old_rel);
    }
    // 先移除所有旧文件再放入所有新文件，同批前置更新可相互满足。
    let mut disabled_files = HashMap::new();
    for (_, temporary_path, target_path) in replacements {
        let rel = mod_relative_name(target_path)?;
        let enabled = !rel.to_ascii_lowercase().ends_with(".disabled");
        let archive_name = if enabled { rel.as_str() } else { &rel[..rel.len() - ".disabled".len()] };
        if !is_mod_archive_name(archive_name, allow_zip) {
            return Err(format!("Mod 更新目标格式不支持当前 Loader：{}", rel));
        }
        if is_zip_archive_name(archive_name) && !is_legacy_forge_zip_mod(temporary_path)? {
            return Err(format!("Mod 更新目标不是可识别的旧版 Forge ZIP：{}", rel));
        }
        let parsed = parse_dependency_file(temporary_path, &rel, loader, &mut budget, true)?;
        let target_files = if enabled {
            &mut files
        } else {
            &mut disabled_files
        };
        if target_files.insert(rel.clone(), parsed).is_some() {
            return Err(format!("Mod 更新目标与其他已安装文件冲突：{}", rel));
        }
    }
    let normalized_loader = normalize_loader(loader);
    let connector_enabled = files
        .values()
        .any(|file| has_active_connector(&file.metadata, &normalized_loader));
    for (rel, file) in files
        .iter()
        .filter(|(rel, _)| original_files.contains_key(*rel))
        .chain(disabled_files.iter())
    {
        validate_changed_mod_loader(rel, file, &normalized_loader, connector_enabled)?;
    }
    let after = select_active_metadata(
        &files
            .values()
            .flat_map(|file| file.metadata.iter())
            .cloned()
            .collect::<Vec<_>>(),
        loader,
    );
    let runtime = java.versions(game_root, &safe_name, mc_version, loader);
    validate_dependency_difference(&before, &after, &runtime, |file, _| {
        original_files.get(file).map(String::as_str)
    })
}

/// 调用方持有实例 Mod 锁，按备份重建在线事务前的集合。
pub(crate) fn validate_mod_download_dependencies(
    game_root: &Path,
    safe_name: &str,
    loader: &str,
    mc_version: &str,
    created_files: &[PathBuf],
    replaced_files: &[(PathBuf, PathBuf)],
    java: &ModJavaRuntime,
) -> Result<Vec<std::fs::File>, String> {
    validate_mod_file_changes(
        game_root,
        safe_name,
        loader,
        mc_version,
        created_files,
        replaced_files,
        true,
        java,
    )
}

pub(crate) fn validate_mod_rollback_dependencies(
    game_root: &Path,
    safe_name: &str,
    loader: &str,
    mc_version: &str,
    created_files: &[PathBuf],
    replaced_files: &[(PathBuf, PathBuf)],
    java: &ModJavaRuntime,
) -> Result<(), String> {
    // 回档可修复已安装的损坏文件，仍严格校验将重新启用的旧版。
    validate_mod_file_changes(
        game_root,
        safe_name,
        loader,
        mc_version,
        created_files,
        replaced_files,
        false,
        java,
    ).map(|_| ())
}

fn validate_mod_file_changes(
    game_root: &Path,
    safe_name: &str,
    loader: &str,
    mc_version: &str,
    created_files: &[PathBuf],
    replaced_files: &[(PathBuf, PathBuf)],
    strict_previous: bool,
    java: &ModJavaRuntime,
) -> Result<Vec<std::fs::File>, String> {
    let safe_name = safe_path_name(safe_name, "版本名")?;
    let mods_dir = version_dir(game_root, &safe_name).join("mods");
    let allow_zip = legacy_forge_accepts_zip(loader, mc_version);
    let relevant = |path: &Path| {
        path.parent() == Some(mods_dir.as_path())
            && path
                .file_name().and_then(|name| name.to_str())
                .is_some_and(|name| is_mod_archive_name(name, allow_zip))
    };
    if !created_files.iter().any(|path| relevant(path))
        && !replaced_files.iter().any(|(path, _)| relevant(path))
    {
        return Ok(Vec::new());
    }
    let mut budget = ModArchiveBudget::default();
    let loader = analysis_loader_context(loader, mc_version);
    let changed_names = created_files
        .iter()
        .chain(replaced_files.iter().map(|(original, _)| original))
        .filter(|path| relevant(path))
        .map(|path| mod_relative_name(path))
        .collect::<Result<HashSet<_>, _>>()?;
    let mut unchanged_files = Vec::new();
    let after_files = read_dependency_files(
        &mods_dir, loader, allow_zip, &mut budget, &changed_names,
        strict_previous.then_some(&mut unchanged_files),
    )?;
    let normalized_loader = normalize_loader(loader);
    let connector_enabled = after_files
        .values()
        .any(|file| has_active_connector(&file.metadata, &normalized_loader));
    for rel in &changed_names {
        if let Some(file) = after_files.get(rel) {
            validate_changed_mod_loader(rel, file, &normalized_loader, connector_enabled)?;
        }
    }
    let mut before_files = after_files.clone();
    for path in created_files.iter().filter(|path| relevant(path)) {
        remove_dependency_file(&mut before_files, &mod_relative_name(path)?, &mut budget)?;
    }
    // 先还原集合成员，再读取备份，避免新旧归档重复占用预算。
    let mut restored_files = HashSet::new();
    for (original, _) in replaced_files.iter().filter(|(path, _)| relevant(path)) {
        let rel = mod_relative_name(original)?;
        if !restored_files.insert(rel.clone()) {
            return Err(format!("Mod 下载备份路径重复：{}", rel));
        }
        remove_dependency_file(&mut before_files, &rel, &mut budget)?;
    }
    for (original, backup) in replaced_files.iter().filter(|(path, _)| relevant(path)) {
        let rel = mod_relative_name(original)?;
        let parsed = parse_dependency_file(backup, &rel, loader, &mut budget, strict_previous)?;
        before_files.insert(rel, parsed);
    }
    let before = select_active_metadata(
        &before_files
            .values()
            .flat_map(|file| file.metadata.iter())
            .cloned()
            .collect::<Vec<_>>(),
        loader,
    );
    let after = select_active_metadata(
        &after_files
            .values()
            .flat_map(|file| file.metadata.iter())
            .cloned()
            .collect::<Vec<_>>(),
        loader,
    );
    let mut previous_files = HashMap::<_, Option<&str>>::new();
    for item in &before {
        let file = Some(item.file.as_str());
        previous_files
            .entry(normalize_mod_id(&item.mod_id))
            .and_modify(|previous| {
                if *previous != file {
                    *previous = None;
                }
            })
            .or_insert(file);
    }
    // 同一新 JAR 可能合并多个旧 JAR，每个 Mod ID 分别关联其原始文件。
    let mut original_files = HashMap::<_, HashMap<_, _>>::new();
    for item in &after {
        let id = normalize_mod_id(&item.mod_id);
        if let Some(previous) = previous_files.get(&id).copied().flatten() {
            original_files
                .entry(item.file.as_str())
                .or_default()
                .insert(id, previous);
        }
    }
    let runtime = java.versions(game_root, &safe_name, mc_version, loader);
    validate_dependency_difference(&before, &after, &runtime, |file, mod_id| {
        let originals = original_files.get(file)?;
        originals.get(mod_id).copied().or_else(|| {
            // 内嵌依赖可沿用唯一的外层文件来源。多个来源时按原始文件名核对。
            let mut files = originals.values().copied();
            let first = files.next()?;
            files.all(|file| file == first).then_some(first)
        })
    })?;
    Ok(unchanged_files)
}

fn validate_changed_mod_loader(
    rel: &str,
    file: &DependencyFileMetadata,
    loader: &str,
    connector_enabled: bool,
) -> Result<(), String> {
    // 多 Loader 包只需有适用的真实描述符，合法的无 Mod ID 运行库在解析时已识别。
    if !file.metadata.is_empty()
        && !file
            .metadata
            .iter()
            .any(|item| loader_is_compatible(loader, &item.loader, connector_enabled))
    {
        return Err(format!("{} 的 JAR 描述符不支持实例 Loader {}", rel, loader));
    }
    Ok(())
}

fn validate_dependency_difference<'a>(
    before: &[ModMetadata],
    after: &[ModMetadata],
    runtime: &HashMap<String, Vec<String>>,
    original_file: impl Fn(&str, &str) -> Option<&'a str>,
) -> Result<(), String> {
    let key = |issue: &MissingDependencyIssue, file: String| {
        (
            file,
            normalize_mod_id(&issue.mod_id),
            issue.dependency_id.clone(),
            issue
                .version_req
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
        )
    };
    let previous_missing: HashSet<_> = detect_missing_dependencies(before, runtime)
        .iter()
        .map(|issue| key(issue, issue.file.clone()))
        .collect();
    let mut errors = Vec::new();
    for issue in detect_missing_dependencies(after, runtime) {
        let previous_file = original_file(&issue.file, &normalize_mod_id(&issue.mod_id))
            .map_or_else(|| issue.file.clone(), str::to_owned);
        if !previous_missing.contains(&key(&issue, previous_file)) {
            let relation = if issue.requirement.is_none() || issue.dependency_id.starts_with("与 ")
            {
                "："
            } else {
                " 需要 "
            };
            errors.push(format!(
                "{}{}{} {}",
                issue.mod_name, relation, issue.dependency_id, issue.version_req
            ));
        }
    }
    let duplicate_key = |issue: &DuplicateIssue, rename: bool| {
        let mut files: Vec<_> = issue
            .files
            .iter()
            .map(|entry| {
                if rename {
                    original_file(&entry.file, &issue.mod_id)
                        .map_or_else(|| entry.file.clone(), str::to_owned)
                } else {
                    entry.file.clone()
                }
            })
            .collect();
        files.sort();
        (issue.mod_id.clone(), files)
    };
    let previous_duplicates: HashSet<_> = detect_duplicates(before)
        .iter()
        .map(|issue| duplicate_key(issue, false))
        .collect();
    for issue in detect_duplicates(after) {
        if !previous_duplicates.contains(&duplicate_key(&issue, true)) {
            errors.push(format!(
                "Mod ID {} 重复：{}",
                issue.mod_id,
                issue
                    .files
                    .iter()
                    .map(|entry| entry.file.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
    }
    errors.sort();
    errors.dedup();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "本次操作会产生依赖或身份冲突，已取消提交：{}",
            errors.join("；")
        ))
    }
}

#[derive(Default)]
pub(crate) struct InstalledModMetadata {
    files: HashMap<String, DependencyFileMetadata>,
    archive_budget: ModArchiveBudget,
    mc_version: String,
}

impl InstalledModMetadata {
    #[cfg(test)]
    pub(crate) fn load(mods_dir: &Path, loader: &str) -> Self {
        Self::load_for_game(mods_dir, loader, "").unwrap()
    }

    pub(crate) fn load_for_game(
        mods_dir: &Path,
        loader: &str,
        mc_version: &str,
    ) -> Result<Self, String> {
        let mut metadata = Self {
            mc_version: mc_version.to_string(),
            ..Self::default()
        };
        metadata.refresh(mods_dir, loader, None)?;
        Ok(metadata)
    }

    pub(crate) fn refresh(
        &mut self,
        mods_dir: &Path,
        loader: &str,
        changed_file: Option<&str>,
    ) -> Result<HashSet<String>, String> {
        let loader = analysis_loader_context(loader, &self.mc_version);
        let mut files = match std::fs::metadata(mods_dir) {
            Ok(_) => list_jar_files(mods_dir, legacy_forge_accepts_zip(loader, &self.mc_version))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(format!("读取 Mod 目录失败：{}", error)),
        };
        files.sort();
        let files = files
            .into_iter()
            .map(|path| mod_relative_name(&path).map(|rel| (path, rel)))
            .collect::<Result<Vec<_>, _>>()?;
        let current_files = files
            .iter()
            .map(|(_, rel)| rel.clone())
            .collect::<HashSet<_>>();
        let changed_path = changed_file.map(|file| format!("mods/{}", file));
        let removed_files = self
            .files
            .keys()
            .filter(|rel| !current_files.contains(*rel))
            .cloned()
            .collect::<HashSet<_>>();
        let mut changed_files = removed_files.clone();
        let mut budget = self.archive_budget.clone();
        for (rel, file) in &self.files {
            if removed_files.contains(rel) || changed_path.as_ref() == Some(rel) {
                budget.remove_usage(file.usage)?;
            }
        }
        let mut updates = Vec::new();
        for (path, rel_path) in files {
            if self.files.contains_key(&rel_path) && changed_path.as_ref() != Some(&rel_path) {
                continue;
            }
            let before = budget.usage();
            let parsed = match parse_mod_jar_with_budget(&path, &rel_path, loader, &mut budget) {
                Ok(parsed) => parsed,
                Err(error) => {
                    // 本次候选或累计超限必须中止事务，不能把解析失败当成没有重复身份。
                    if changed_path.as_ref() == Some(&rel_path) || budget.exceeds_limits() {
                        return Err(format!("读取 {} 的 Mod 身份失败：{}", rel_path, error));
                    }
                    eprintln!(
                        "[mod-download] 跳过无法识别的已有文件 {}：{}",
                        rel_path, error
                    );
                    Vec::new()
                }
            };
            // 普通坏包可能已消耗部分预算，也要记账，删除后才能完整释放。
            let usage = budget.usage_since(before);
            changed_files.insert(rel_path.clone());
            updates.push((
                rel_path,
                DependencyFileMetadata {
                    metadata: parsed,
                    usage,
                },
            ));
        }
        // 解析全部成功后再发布索引；出错时保留原身份及预算，由调用方回滚文件。
        self.files.retain(|file, _| !removed_files.contains(file));
        self.files.extend(updates);
        self.archive_budget = budget;
        Ok(changed_files)
    }

    pub(crate) fn active_files(&self, loader: &str) -> HashSet<String> {
        self.active_metadata(loader).into_iter().map(|item| item.file).collect()
    }

    #[cfg(test)]
    pub(crate) fn active_ids(&self, loader: &str) -> (HashSet<String>, HashSet<String>) {
        let active_metadata = self.active_metadata(loader);
        let active_files = active_metadata
            .iter()
            .map(|item| item.file.clone())
            .collect();
        let mut ids = HashSet::new();
        append_metadata_ids(&mut ids, &active_metadata);
        (ids, active_files)
    }

    pub(crate) fn active_primary_ids(&self, file_name: &str, loader: &str) -> HashSet<String> {
        let file = format!("mods/{}", file_name);
        self.active_metadata(loader)
            .iter()
            .filter(|item| item.file == file)
            .map(|item| normalize_mod_id(&item.mod_id))
            .filter(|id| !id.is_empty())
            .collect()
    }

    pub(crate) fn active_primary_id_sets(&self, loader: &str) -> HashMap<String, HashSet<String>> {
        let mut by_file = HashMap::<String, HashSet<String>>::new();
        for item in self.active_metadata(loader) {
            let id = normalize_mod_id(&item.mod_id);
            if !id.is_empty() && self.files.contains_key(&item.file) {
                by_file.entry(item.file).or_default().insert(id);
            }
        }
        by_file
    }

    fn active_metadata(&self, loader: &str) -> Vec<ModMetadata> {
        let mods = self
            .files
            .values()
            .flat_map(|file| &file.metadata)
            .cloned()
            .collect::<Vec<_>>();
        // 汇总后再选描述符，独立 Connector 文件才能为其他 Fabric 文件提供兼容上下文。
        select_active_metadata(&mods, analysis_loader_context(loader, &self.mc_version))
    }
}

#[cfg(test)]
fn collect_installed_mod_ids(
    mods_dir: &Path,
    loader: &str,
    active_files: &mut HashSet<String>,
) -> HashSet<String> {
    let (ids, files) = InstalledModMetadata::load(mods_dir, loader).active_ids(loader);
    *active_files = files;
    ids
}

#[cfg(test)]
pub(crate) fn read_mod_ids_from_file(path: &Path, loader: &str) -> Result<HashSet<String>, String> {
    let rel_path = path
        .file_name()
        .map(|value| format!("mods/{}", value.to_string_lossy()))
        .unwrap_or_default();
    let mut archive_budget = ModArchiveBudget::default();
    let metadata = parse_mod_jar_with_budget(path, &rel_path, loader, &mut archive_budget)?;
    let mut ids = HashSet::new();
    append_metadata_ids(&mut ids, &select_active_metadata(&metadata, loader));
    Ok(ids)
}

#[cfg(test)]
pub(crate) fn read_primary_mod_ids_from_file(path: &Path) -> Result<HashSet<String>, String> {
    let mut budget = ModArchiveBudget::default();
    let mut archive = open_mod_archive(path, &mut budget)?;
    // 替换文件只比较顶层声明的身份，内嵌库和 provides 别名不能证明两个文件是同一个 Mod。
    Ok(parse_declared_metadata(&mut archive, "")?
        .iter()
        .map(|item| normalize_mod_id(&item.mod_id))
        .filter(|id| !id.is_empty())
        .collect())
}

pub(crate) struct ActiveReplacementMod {
    pub(crate) ids: HashSet<String>,
    pub(crate) file: std::fs::File,
}

pub(crate) fn read_active_primary_mod_ids_for_replacement(
    mods_dir: &Path,
    candidate_path: &Path,
    loader: &str,
    mc_version: &str,
) -> Result<HashMap<PathBuf, ActiveReplacementMod>, String> {
    let read = |path: &Path, file: std::fs::File| {
        let mut archive = open_mod_archive_from_file(file, &mut ModArchiveBudget::default())?;
        let metadata = parse_declared_metadata(&mut archive, &path.to_string_lossy())?;
        Ok::<_, String>((metadata, archive.into_inner()))
    };
    let (mut metadata, candidate) = read(
        candidate_path, crate::downloader::fs::open_stable_read(candidate_path)?,
    )?;
    let mut files = HashMap::from([(candidate_path.to_path_buf(), candidate)]);
    for path in list_jar_files(mods_dir, legacy_forge_accepts_zip(loader, mc_version))? {
        if path == candidate_path {
            continue;
        }
        // 暂时不可读的旧文件也可能恢复加载，不能据此排除身份冲突。
        let opened = crate::downloader::fs::open_stable_read(&path)
            .map_err(|error| format!("无法核对已有 Mod {}，请关闭占用程序后重试: {error}", path.display()))?;
        if let Ok((parsed, file)) = read(&path, opened) {
            files.insert(path, file);
            metadata.extend(parsed);
        }
    }
    let mut identities = HashMap::<PathBuf, HashSet<String>>::new();
    for item in select_active_metadata(&metadata, analysis_loader_context(loader, mc_version)) {
        let id = normalize_mod_id(&item.mod_id);
        if !id.is_empty() {
            identities
                .entry(PathBuf::from(item.file))
                .or_default()
                .insert(id);
        }
    }
    Ok(identities.into_iter().filter_map(|(path, ids)| {
        // 保留解析同一对象的只读句柄，调用方只对真正的冲突计算摘要。
        let file = files.remove(&path)?;
        Some((path, ActiveReplacementMod { ids, file }))
    }).collect())
}

#[cfg(test)]
fn append_metadata_ids(ids: &mut HashSet<String>, metadata: &[ModMetadata]) {
    ids.extend(collect_provided_mod_versions(metadata).into_keys());
}

fn should_ignore_unidentified_file(path: &Path, loader: &str) -> bool {
    let loader = normalize_loader(loader);
    if !matches!(
        loader.as_str(),
        "forge" | "neoforge" | LEGACY_NEOFORGE_CONTEXT
    ) {
        return false;
    }

    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return false;
    };
    if matches!(loader.as_str(), "neoforge" | LEGACY_NEOFORGE_CONTEXT) {
        // NeoForge 按 Manifest 类型发现库；这类 JAR 合法且没有顶层 Mod ID。
        if let Ok(Some(text)) = read_zip_text(&mut archive, "META-INF/MANIFEST.MF") {
            let attributes = manifest_main_attributes(&text);
            if matches!(
                attributes.get("fmlmodtype").map(String::as_str),
                Some("LIBRARY" | "GAMELIBRARY")
            ) {
                return true;
            }
        }
    }
    let has_provider = archive
        .by_name("META-INF/services/net.minecraftforge.forgespi.language.IModLanguageProvider")
        .is_ok();
    has_provider
}

fn read_mod_metadata_with_cache(
    path: &Path,
    rel_path: &str,
    loader: &str,
    cache: &mut ModMetaCache,
    cache_changed: &mut bool,
    archive_budget: &mut ModArchiveBudget,
) -> Result<Vec<ModMetadata>, String> {
    let mut file = crate::downloader::fs::open_stable_read(path)?;
    let metadata = file.metadata().map_err(|error| format!("读取文件信息失败: {error}"))?;
    let size = metadata.len();
    // 在同一文件句柄上先检查大小，再计算摘要。
    validate_mod_file_size(size)?;
    let modified_time = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let content_sha1 = crate::downloader::fs::hash_reader_sha1(&mut file, None)?;
    let normalized_loader = normalize_loader(loader);
    if let Some(cached) = cache.files.get(rel_path) {
        if cached.size == size
            && cached.modified_time == modified_time
            && cached.content_sha1 == content_sha1
            && cached.loader == normalized_loader
            && archive_budget.try_reuse_usage(cached.archive_usage)
        {
            if let Some(err) = &cached.parse_error {
                return Err(err.clone());
            }
            return Ok(cached.mods.clone());
        }
    }

    // 累计超限时重走解析过程，让命中缓存和首次检测在同一步报告超限。
    file.rewind().map_err(|error| format!("重新读取 Mod 文件失败: {error}"))?;
    let before = archive_budget.usage();
    let parsed = open_mod_archive_from_file(file, archive_budget)
        .and_then(|mut archive| parse_zip_archive(&mut archive, rel_path, loader, archive_budget));
    let archive_usage = archive_budget.usage_since(before);
    match parsed {
        Ok(mods) => {
            cache.files.insert(
                rel_path.to_string(),
                CachedModFile {
                    path: rel_path.to_string(),
                    size,
                    modified_time,
                    content_sha1,
                    loader: normalized_loader.clone(),
                    mods: mods.clone(),
                    archive_usage,
                    parse_error: None,
                },
            );
            *cache_changed = true;
            Ok(mods)
        }
        Err(err) => {
            if err.contains("累计") {
                return Err(err);
            }
            cache.files.insert(
                rel_path.to_string(),
                CachedModFile {
                    path: rel_path.to_string(),
                    size,
                    modified_time,
                    content_sha1,
                    loader: normalized_loader,
                    mods: Vec::new(),
                    archive_usage,
                    parse_error: Some(err.clone()),
                },
            );
            *cache_changed = true;
            Err(err)
        }
    }
}

fn validate_mod_file_size(size: u64) -> Result<(), String> {
    if size > MAX_MOD_JAR_SIZE {
        return Err(format!("Mod 文件超过检测限制: {size} bytes"));
    }
    Ok(())
}

/// 解析顶层 jar 的 Fabric/Quilt/Forge/NeoForge 元数据；内嵌 jar 不作为独立 Mod 参与检测。
fn parse_mod_jar_with_budget(
    path: &Path,
    rel_path: &str,
    loader: &str,
    budget: &mut ModArchiveBudget,
) -> Result<Vec<ModMetadata>, String> {
    let mut archive = open_mod_archive(path, budget)?;
    parse_zip_archive(&mut archive, rel_path, loader, budget)
}

pub(crate) fn open_mod_archive_for_icon(path: &Path) -> Result<zip::ZipArchive<std::fs::File>, String> {
    open_mod_archive(path, &mut ModArchiveBudget::default())
}

fn open_mod_archive(
    path: &Path,
    budget: &mut ModArchiveBudget,
) -> Result<zip::ZipArchive<std::fs::File>, String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    let file = std::fs::File::open(path).map_err(|e| format!("打开失败: {}", e))?;
    open_mod_archive_from_file(file, budget)
}

fn open_mod_archive_from_file<R: std::borrow::Borrow<std::fs::File> + Read + Seek>(
    file: R,
    budget: &mut ModArchiveBudget,
) -> Result<zip::ZipArchive<R>, String> {
    let file_size = file.borrow().metadata()
        .map_err(|e| format!("读取文件信息失败: {}", e))?
        .len();
    validate_mod_file_size(file_size)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("读取 Jar 失败: {}", e))?;
    validate_mod_archive(&mut archive, budget)?;
    Ok(archive)
}

fn validate_mod_archive<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    budget: &mut ModArchiveBudget,
) -> Result<(), String> {
    budget.record_archive(archive)
}

fn parse_zip_archive<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    rel_path: &str,
    loader: &str,
    budget: &mut ModArchiveBudget,
) -> Result<Vec<ModMetadata>, String> {
    let mut out = parse_declared_metadata(archive, rel_path)?;
    attach_fabric_embedded_provides(archive, &mut out, loader, budget)?;
    attach_forge_embedded_provides(archive, rel_path, &mut out, loader, budget)?;
    set_instance_loader(&mut out, &normalize_loader(loader));
    Ok(out)
}

fn set_instance_loader(mods: &mut [ModMetadata], loader: &str) {
    for item in mods {
        item.rules.instance_loader = loader.to_string();
        set_instance_loader(&mut item.embedded_mods, loader);
    }
}

fn parse_declared_metadata<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    rel_path: &str,
) -> Result<Vec<ModMetadata>, String> {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let mut collect = |result: Result<Vec<ModMetadata>, String>| match result {
        Ok(mods) => {
            let found = !mods.is_empty();
            out.extend(mods);
            found
        }
        Err(error) => {
            errors.push(error);
            false
        }
    };

    for (name, parse) in [
        ("fabric.mod.json", parse_fabric_value as fn(&str, &serde_json::Value) -> Vec<ModMetadata>),
        ("quilt.mod.json", parse_quilt_value),
    ] {
        collect(read_zip_text(archive, name).and_then(|text| match text {
            Some(text) => parse_json_metadata(&text, name).map(|json| parse(rel_path, &json)),
            None => Ok(Vec::new()),
        }));
    }

    let neoforge_text = read_zip_text(archive, "META-INF/neoforge.mods.toml");
    let forge_text = read_zip_text(archive, "META-INF/mods.toml");
    let manifest = if neoforge_text.as_ref().is_ok_and(Option::is_some)
        || forge_text.as_ref().is_ok_and(Option::is_some)
    {
        match read_zip_text(archive, "META-INF/MANIFEST.MF") {
            Ok(Some(text)) => manifest_main_attributes(&text),
            Ok(None) => HashMap::new(),
            Err(error) => {
                collect(Err(error));
                HashMap::new()
            }
        }
    } else {
        HashMap::new()
    };
    let jar_version = manifest.get("implementation-version").map(String::as_str);
    let mut has_forge_descriptor = false;
    for (text, neoforge) in [(neoforge_text, true), (forge_text, false)] {
        has_forge_descriptor |= collect(text.and_then(|text| match text {
            Some(text) => {
                let loader = if neoforge { "neoforge" } else { forge_descriptor_loader(&text) };
                parse_forge_mods_toml_with_manifest(rel_path, &text, loader, jar_version)
            }
            None => Ok(Vec::new()),
        }));
    }
    if !has_forge_descriptor {
        for metadata_path in ["mcmod.info", "META-INF/mcmod.info"] {
            if collect(read_zip_text(archive, metadata_path).and_then(|text| match text {
                Some(text) => parse_mcmod_info(rel_path, &text),
                None => Ok(Vec::new()),
            })) {
                break;
            }
        }
    }
    if out.is_empty() && !errors.is_empty() {
        return Err(errors.join("；"));
    }
    Ok(out)
}

fn manifest_main_attributes(text: &str) -> HashMap<String, String> {
    let mut attributes = HashMap::<String, String>::new();
    let mut current_key = None;
    // Manifest 续行只去掉一个前导空格。首个空行后的条目不能覆盖主属性。
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if let Some(continued) = line.strip_prefix(' ') {
            if let Some(value) = current_key.as_ref().and_then(|key| attributes.get_mut(key)) {
                value.push_str(continued);
            }
        } else if let Some((key, value)) = line.split_once(": ") {
            let key = key.to_ascii_lowercase();
            attributes.insert(key.clone(), value.to_string());
            current_key = Some(key);
        } else {
            current_key = None;
        }
    }
    attributes
}

fn normalize_loader(loader: &str) -> String {
    loader.trim().to_ascii_lowercase()
}

const LEGACY_NEOFORGE_CONTEXT: &str = "neoforge_legacy_1_20_1";

fn analysis_loader_context<'a>(loader: &'a str, mc_version: &str) -> &'a str {
    // 兼容上下文同时进入描述符选择和缓存键，避免旧缓存继续丢弃 Forge 内嵌依赖。
    if crate::mod_download::legacy_neoforge_uses_forge_mods(loader, mc_version) {
        LEGACY_NEOFORGE_CONTEXT
    } else {
        loader
    }
}

fn forge_descriptor_loader(text: &str) -> &'static str {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return "forge";
    };
    let has_neoforge_dependency = value
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|table| table.values())
        .filter_map(toml::Value::as_array)
        .flatten()
        .any(|dependency| {
            dependency
                .get("modId")
                .and_then(toml::Value::as_str)
                .is_some_and(|id| id.eq_ignore_ascii_case("neoforge"))
        });
    if has_neoforge_dependency {
        "neoforge"
    } else {
        "forge"
    }
}

fn attach_fabric_embedded_provides<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    mods: &mut [ModMetadata],
    instance_loader: &str,
    budget: &mut ModArchiveBudget,
) -> Result<(), String> {
    for (descriptor, loader) in [("fabric.mod.json", "fabric"), ("quilt.mod.json", "quilt")] {
        if !mods
            .iter()
            .any(|item| item.loader == loader && !item.server_only)
        {
            continue;
        }
        if let Some(text) = read_zip_text(archive, descriptor)? {
            let json = parse_json_metadata(&text, descriptor)?;
            let effective_loader = if normalize_loader(instance_loader) == "quilt" {
                "quilt"
            } else {
                loader
            };
            let embedded = collect_embedded_metadata(archive, &json, effective_loader, 0, budget)?;
            if let Some(first) = mods.iter_mut().find(|item| item.loader == loader) {
                attach_embedded_metadata(first, embedded);
            }
        }
    }
    Ok(())
}

fn read_zip_text<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<Option<String>, String> {
    match archive.by_name(name) {
        Ok(mut entry) => {
            if entry.size() > MAX_MOD_METADATA_SIZE {
                return Err(format!("{} 超过元数据大小限制", name));
            }
            let mut bytes = Vec::with_capacity(entry.size() as usize);
            let mut limited = (&mut entry).take(MAX_MOD_METADATA_SIZE + 1);
            limited
                .read_to_end(&mut bytes)
                .map_err(|e| format!("读取 {} 失败: {}", name, e))?;
            if bytes.len() as u64 > MAX_MOD_METADATA_SIZE {
                return Err(format!("{} 超过元数据大小限制", name));
            }
            let text =
                String::from_utf8(bytes).map_err(|e| format!("读取 {} 失败: {}", name, e))?;
            Ok(Some(text))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(format!("读取 {} 失败: {}", name, e)),
    }
}

fn parse_json_metadata(text: &str, label: &str) -> Result<serde_json::Value, String> {
    let text = text.trim_start_matches('\u{feff}');
    match serde_json::from_str(text) {
        Ok(value) => Ok(value),
        Err(first_err) => {
            let cleaned = strip_json_control_chars(text);
            serde_json::from_str(&cleaned)
                .map_err(|_| format!("解析 {} 失败: {}", label, first_err))
        }
    }
}

fn strip_json_control_chars(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn read_zip_bytes<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<Option<Vec<u8>>, String> {
    match archive.by_name(name) {
        Ok(mut entry) => {
            if entry.size() > MAX_EMBEDDED_JAR_SIZE {
                return Err(format!("{} 超过内嵌 JAR 大小限制", name));
            }
            let mut bytes = Vec::with_capacity(entry.size() as usize);
            let mut limited = (&mut entry).take(MAX_EMBEDDED_JAR_SIZE + 1);
            limited
                .read_to_end(&mut bytes)
                .map_err(|e| format!("读取 {} 失败: {}", name, e))?;
            if bytes.len() as u64 > MAX_EMBEDDED_JAR_SIZE {
                return Err(format!("{} 超过内嵌 JAR 大小限制", name));
            }
            Ok(Some(bytes))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(format!("读取 {} 失败: {}", name, e)),
    }
}

fn parse_fabric_value(rel_path: &str, json: &serde_json::Value) -> Vec<ModMetadata> {
    let mod_id = json["id"].as_str().unwrap_or("").trim();
    if mod_id.is_empty() {
        return Vec::new();
    }

    let schema = json["schemaVersion"].as_u64().unwrap_or(0);
    // 缺少 schemaVersion 时按 Fabric v0 读取 requires、conflicts 和 side。
    let (depends_key, breaks_key, side_key) = if schema == 0 {
        ("requires", "conflicts", "side")
    } else {
        ("depends", "breaks", "environment")
    };
    let mut dependencies = Vec::new();
    if let Some(depends) = json[depends_key].as_object() {
        for (dep_id, value) in depends {
            dependencies.push(DependencyRequirement {
                mod_id: dep_id.to_string(),
                version_req: json_dependency_value_to_string(value),
                required: true,
                alternatives: None,
                unless: None,
            });
        }
    }

    let mut breaks = Vec::new();
    if let Some(values) = json[breaks_key].as_object() {
        for (id, value) in values {
            breaks.push(DependencyRequirement {
                mod_id: id.clone(),
                version_req: json_dependency_value_to_string(value),
                required: true,
                alternatives: None,
                unless: None,
            });
        }
    }
    vec![ModMetadata {
        file: rel_path.to_string(),
        mod_id: mod_id.to_string(),
        name: json["name"].as_str().unwrap_or(mod_id).to_string(),
        version: json["version"].as_str().unwrap_or("").to_string(),
        loader: "fabric".to_string(),
        server_only: fabric_server_only(&json[side_key]),
        provides: if schema == 0 {
            Vec::new()
        } else {
            collect_json_provides(json)
        },
        provided_versions: HashMap::new(),
        embedded_mods: Vec::new(),
        jarjar: None,
        rules: LoaderRules {
            fabric_schema: schema,
            breaks,
            ..Default::default()
        },
        dependencies,
    }]
}

fn fabric_server_only(environment: &serde_json::Value) -> bool {
    match environment {
        serde_json::Value::String(value) => value == "server",
        serde_json::Value::Array(values) => {
            values.iter().any(|value| value.as_str() == Some("server"))
                && !values
                    .iter()
                    .any(|value| matches!(value.as_str(), Some("client" | "*")))
        }
        _ => false,
    }
}

fn parse_quilt_value(rel_path: &str, json: &serde_json::Value) -> Vec<ModMetadata> {
    let loader = &json["quilt_loader"];
    let mod_id = loader["id"].as_str().unwrap_or("").trim();
    if mod_id.is_empty() {
        return Vec::new();
    }

    let mut dependencies = Vec::new();
    collect_quilt_dependencies(&loader["depends"], &mut dependencies);
    let mut breaks = Vec::new();
    collect_quilt_dependencies(&loader["breaks"], &mut breaks);

    let (provides, provided_versions) = collect_quilt_provides(loader);
    vec![ModMetadata {
        file: rel_path.to_string(),
        mod_id: mod_id.to_string(),
        name: loader["metadata"]["name"]
            .as_str()
            .unwrap_or(mod_id)
            .to_string(),
        version: loader["version"].as_str().unwrap_or("").to_string(),
        loader: "quilt".to_string(),
        server_only: json["minecraft"]["environment"].as_str() == Some("dedicated_server"),
        provides,
        provided_versions,
        embedded_mods: Vec::new(),
        jarjar: None,
        rules: LoaderRules {
            group: loader["group"].as_str().unwrap_or("").to_string(),
            load_type: loader["load_type"]
                .as_str()
                .unwrap_or("if_required")
                .to_string(),
            breaks,
            ..Default::default()
        },
        dependencies,
    }]
}

fn embedded_jar_paths(json: &serde_json::Value) -> Vec<String> {
    // Quilt 的路径位于 quilt_loader.jars，不能套用 Fabric 的根级对象数组。
    if json["quilt_loader"].is_object() {
        return json["quilt_loader"]["jars"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
    }
    if json["schemaVersion"].as_u64().unwrap_or(0) == 0 {
        return Vec::new();
    }
    json["jars"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["file"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn attach_embedded_metadata(item: &mut ModMetadata, mut embedded: Vec<ModMetadata>) {
    fn assign_file(items: &mut [ModMetadata], file: &str) {
        for item in items {
            item.file = file.to_string();
            assign_file(&mut item.embedded_mods, file);
        }
    }
    assign_file(&mut embedded, &item.file);
    item.embedded_mods.extend(embedded);
}

fn collect_embedded_metadata<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    json: &serde_json::Value,
    loader: &str,
    depth: usize,
    budget: &mut ModArchiveBudget,
) -> Result<Vec<ModMetadata>, String> {
    let paths = embedded_jar_paths(json);
    if !paths.is_empty() && depth >= MAX_EMBEDDED_JAR_DEPTH {
        return Err("内嵌 JAR 层级超过检测限制".to_string());
    }
    let mut out = Vec::new();
    for nested_path in paths {
        budget.record_embedded_jar()?;
        let Some(bytes) = read_zip_bytes(archive, &nested_path)? else {
            continue;
        };
        let Ok(mut nested_archive) = zip::ZipArchive::new(Cursor::new(bytes)) else {
            continue;
        };
        validate_mod_archive(&mut nested_archive, budget)?;
        let metadata = parse_declared_metadata(&mut nested_archive, &nested_path)?;
        let mut active = select_metadata_for_environment(&metadata, loader, loader == "fabric");
        // 只沿生效描述符递归，服务端或其他 Loader 的父包不会泄漏内部客户端候选。
        if let Some(first) = active.first_mut().filter(|item| !item.server_only) {
            let descriptor = match first.loader.as_str() {
                "fabric" => Some("fabric.mod.json"),
                "quilt" => Some("quilt.mod.json"),
                _ => None,
            };
            if let Some(descriptor) = descriptor {
                if let Some(text) = read_zip_text(&mut nested_archive, descriptor)? {
                    let json = parse_json_metadata(&text, descriptor)?;
                    let embedded = collect_embedded_metadata(
                        &mut nested_archive,
                        &json,
                        loader,
                        depth + 1,
                        budget,
                    )?;
                    attach_embedded_metadata(first, embedded);
                }
            }
        }
        out.extend(active);
    }
    Ok(out)
}

#[cfg(test)]
fn collect_embedded_provided_mod_versions<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    json: &serde_json::Value,
    loader: &str,
    depth: usize,
    budget: &mut ModArchiveBudget,
) -> Result<HashMap<String, Vec<String>>, String> {
    Ok(collect_provided_mod_versions(&collect_embedded_metadata(
        archive, json, loader, depth, budget,
    )?))
}

fn attach_forge_embedded_provides<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    rel_path: &str,
    mods: &mut Vec<ModMetadata>,
    instance_loader: &str,
    budget: &mut ModArchiveBudget,
) -> Result<(), String> {
    if !mods.is_empty() {
        for loader in ["forge", "neoforge"] {
            if let Some(first) = mods.iter_mut().find(|item| item.loader == loader) {
                let embedded_loader = if instance_loader == LEGACY_NEOFORGE_CONTEXT {
                    instance_loader
                } else {
                    loader
                };
                let embedded =
                    collect_forge_embedded_metadata(archive, embedded_loader, rel_path, 0, budget)?;
                append_unique_ids(
                    &mut first.provides,
                    collect_rel_path_provided_mod_ids(rel_path),
                );
                attach_embedded_metadata(first, embedded);
            }
        }
        return Ok(());
    }
    let loader = if instance_loader == LEGACY_NEOFORGE_CONTEXT {
        LEGACY_NEOFORGE_CONTEXT
    } else if normalize_loader(instance_loader) == "neoforge" {
        "neoforge"
    } else {
        "forge"
    };
    let embedded = collect_forge_embedded_metadata(archive, loader, rel_path, 0, budget)?;
    let provides = collect_rel_path_provided_mod_ids(rel_path);
    if embedded.is_empty() && provides.is_empty() {
        return Ok(());
    }
    let mod_id = format_analyze_mod_file_name_fallback(rel_path);
    let mut metadata = ModMetadata {
        file: rel_path.to_string(),
        mod_id: mod_id.clone(),
        name: mod_id,
        version: String::new(),
        loader: loader.to_string(),
        server_only: false,
        provides,
        provided_versions: HashMap::new(),
        dependencies: Vec::new(),
        embedded_mods: Vec::new(),
        jarjar: None,
        rules: Default::default(),
    };
    attach_embedded_metadata(&mut metadata, embedded);
    mods.push(metadata);
    Ok(())
}

fn collect_forge_embedded_metadata<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    loader: &str,
    container_path: &str,
    depth: usize,
    budget: &mut ModArchiveBudget,
) -> Result<Vec<ModMetadata>, String> {
    let declared = collect_jarjar_metadata(archive);
    let mut paths: Vec<_> = declared.keys().cloned().collect();
    paths.sort();
    // 目录位置不是加载声明；未列入 JarJar 清单的文件不能满足游戏依赖。
    if !paths.is_empty() && depth >= MAX_EMBEDDED_JAR_DEPTH {
        return Err("内嵌 JAR 层级超过检测限制".to_string());
    }
    let mut out = Vec::new();
    for nested_path in paths {
        budget.record_embedded_jar()?;
        let Some(bytes) = read_zip_bytes(archive, &nested_path)? else {
            continue;
        };
        let Ok(mut nested_archive) = zip::ZipArchive::new(Cursor::new(bytes)) else {
            continue;
        };
        validate_mod_archive(&mut nested_archive, budget)?;
        let metadata = parse_declared_metadata(&mut nested_archive, &nested_path)?;
        let mut active = select_active_metadata(&metadata, loader);
        if metadata.is_empty() {
            let ids = collect_jar_path_provided_mod_ids(&nested_path);
            if !ids.is_empty() {
                active.push(ModMetadata {
                    file: nested_path.clone(),
                    mod_id: ids[0].clone(),
                    name: ids[0].clone(),
                    version: String::new(),
                    loader: loader.to_string(),
                    server_only: false,
                    provides: ids,
                    provided_versions: HashMap::new(),
                    dependencies: Vec::new(),
                    embedded_mods: Vec::new(),
                    jarjar: None,
                    rules: Default::default(),
                });
            }
        }
        if let Some(entry) = declared.get(&nested_path) {
            if active.is_empty() {
                // 普通 Java 库也参与 Maven 范围求解，但不能伪造一个可提供给 Mod 的身份。
                active.push(ModMetadata {
                    file: nested_path.clone(),
                    mod_id: String::new(),
                    name: entry.identifier.clone(),
                    version: entry.artifact_version.clone(),
                    loader: loader.to_string(),
                    server_only: false,
                    provides: Vec::new(),
                    provided_versions: HashMap::new(),
                    dependencies: Vec::new(),
                    embedded_mods: Vec::new(),
                    jarjar: None,
                    rules: LoaderRules {
                        library_only: true,
                        ..Default::default()
                    },
                });
            }
            for item in &mut active {
                let mut entry = entry.clone();
                entry.path = format!("{}!/{}", container_path, nested_path);
                item.jarjar = Some(entry);
            }
        }
        if metadata.is_empty() || !active.is_empty() {
            let embedded = collect_forge_embedded_metadata(
                &mut nested_archive,
                loader,
                &format!("{}!/{}", container_path, nested_path),
                depth + 1,
                budget,
            )?;
            if let Some(first) = active.first_mut() {
                attach_embedded_metadata(first, embedded);
            } else {
                active.extend(embedded);
            }
        }
        out.extend(active);
    }
    Ok(out)
}

fn collect_jarjar_metadata<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> HashMap<String, JarJarMetadata> {
    let Ok(Some(text)) = read_zip_text(archive, "META-INF/jarjar/metadata.json") else {
        return HashMap::new();
    };
    let Ok(json) = parse_json_metadata(&text, "META-INF/jarjar/metadata.json") else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    if let Some(items) = json["jars"].as_array() {
        for item in items {
            let (Some(path), Some(group), Some(artifact), Some(version), Some(range)) = (
                item["path"].as_str(),
                item["identifier"]["group"].as_str(),
                item["identifier"]["artifact"].as_str(),
                item["version"]["artifactVersion"].as_str(),
                item["version"]["range"].as_str(),
            ) else {
                continue;
            };
            out.insert(
                path.to_string(),
                JarJarMetadata {
                    identifier: format!("{}:{}", group, artifact),
                    artifact_version: version.to_string(),
                    version_req: range.to_string(),
                    path: path.to_string(),
                },
            );
        }
    }
    out
}

fn collect_rel_path_provided_mod_ids(rel_path: &str) -> Vec<String> {
    let lower = rel_path.to_ascii_lowercase();
    let mut out = Vec::new();
    if lower.contains("kotlinforforge") {
        out.push("kotlinforforge".to_string());
    }
    out
}

fn collect_jar_path_provided_mod_ids(path: &str) -> Vec<String> {
    let lower = path.to_ascii_lowercase();
    let mut out = Vec::new();
    if lower.contains("kffmod") || lower.contains("kotlinforforge") {
        out.push("kotlinforforge".to_string());
    }
    out
}

fn format_analyze_mod_file_name_fallback(rel_path: &str) -> String {
    rel_path
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or(rel_path)
        .trim_end_matches(".jar")
        .to_string()
}

fn collect_json_provides(json: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(items) = json["provides"].as_array() {
        for item in items {
            if let Some(id) = item.as_str() {
                out.push(id.to_string());
            } else if let Some(id) = item["id"].as_str() {
                out.push(id.to_string());
            }
        }
    }
    out
}

fn collect_quilt_provides(
    loader: &serde_json::Value,
) -> (Vec<String>, HashMap<String, Vec<String>>) {
    let mut ids = Vec::new();
    let mut versions = HashMap::new();
    if let Some(items) = loader["provides"].as_array() {
        for item in items {
            let (id, version) = if let Some(id) = item.as_str() {
                (id.trim(), None)
            } else {
                (
                    item["id"].as_str().unwrap_or("").trim(),
                    item["version"].as_str().map(str::trim),
                )
            };
            if id.is_empty() {
                continue;
            }
            let default_group = item["group"]
                .as_str()
                .or_else(|| loader["group"].as_str())
                .unwrap_or("");
            let (group, id) = id.split_once(':').unwrap_or((default_group, id));
            append_unique_ids(&mut ids, vec![id.to_string()]);
            if let Some(version) = version.filter(|value| !value.is_empty()) {
                versions.insert(normalize_mod_id(id), vec![version.to_string()]);
            }
            if !group.is_empty() {
                // group 只约束带命名空间的依赖，不能改变用于替换文件的主 Mod ID。
                let version = version.unwrap_or_else(|| loader["version"].as_str().unwrap_or(""));
                versions.insert(
                    normalize_mod_id(&format!("{}:{}", group, id)),
                    vec![version.to_string()],
                );
            }
        }
    }
    (ids, versions)
}

fn parse_mcmod_info(rel_path: &str, text: &str) -> Result<Vec<ModMetadata>, String> {
    let value = parse_json_metadata(text, "mcmod.info")?;
    let items = if let Some(items) = value.as_array() {
        items.iter().collect::<Vec<_>>()
    } else if let Some(items) = value["modList"].as_array() {
        items.iter().collect::<Vec<_>>()
    } else if value.is_object() {
        vec![&value]
    } else {
        Vec::new()
    };

    let mut out = Vec::new();
    for item in items {
        let mod_id = item["modid"]
            .as_str()
            .or_else(|| item["modId"].as_str())
            .unwrap_or("")
            .trim();
        if mod_id.is_empty() {
            continue;
        }
        let mut dependencies = Vec::new();
        collect_mcmod_dependencies(&item["requiredMods"], true, &mut dependencies);
        collect_mcmod_dependencies(&item["dependencies"], false, &mut dependencies);
        out.push(ModMetadata {
            file: rel_path.to_string(),
            mod_id: mod_id.to_string(),
            name: item["name"].as_str().unwrap_or(mod_id).to_string(),
            version: item["version"].as_str().unwrap_or("").to_string(),
            loader: "forge".to_string(),
            server_only: false,
            provides: Vec::new(),
            provided_versions: HashMap::new(),
            embedded_mods: Vec::new(),
            jarjar: None,
            rules: Default::default(),
            dependencies,
        });
    }
    Ok(out)
}

fn collect_mcmod_dependencies(
    value: &serde_json::Value,
    entries_are_required: bool,
    out: &mut Vec<DependencyRequirement>,
) {
    let values = value
        .as_array()
        .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
        .or_else(|| value.as_str().map(|item| vec![item]))
        .unwrap_or_default();
    for raw in values {
        for entry in raw.split(';') {
            let entry = entry.trim();
            let required_prefix = ["required-after:", "required-before:"]
                .into_iter()
                .find(|prefix| entry.starts_with(prefix));
            if !entries_are_required && required_prefix.is_none() {
                continue;
            }
            let dependency = required_prefix
                .and_then(|prefix| entry.strip_prefix(prefix))
                .unwrap_or(entry)
                .trim();
            let (mod_id, version_req) = dependency
                .split_once('@')
                .map(|(id, version)| (id.trim(), version.trim()))
                .unwrap_or((dependency, ""));
            if mod_id.is_empty() {
                continue;
            }
            out.push(DependencyRequirement {
                mod_id: mod_id.to_string(),
                version_req: version_req.to_string(),
                required: true,
                alternatives: None,
                unless: None,
            });
        }
    }
}

fn append_unique_ids(target: &mut Vec<String>, ids: Vec<String>) {
    for id in ids {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        if !target
            .iter()
            .any(|item| normalize_mod_id(item) == normalize_mod_id(id))
        {
            target.push(id.to_string());
        }
    }
}

#[cfg(test)]
fn parse_forge_mods_toml(
    rel_path: &str,
    text: &str,
    loader: &str,
) -> Result<Vec<ModMetadata>, String> {
    parse_forge_mods_toml_with_manifest(rel_path, text, loader, None)
}

fn parse_forge_mods_toml_with_manifest(
    rel_path: &str,
    text: &str,
    loader: &str,
    jar_version: Option<&str>,
) -> Result<Vec<ModMetadata>, String> {
    let value: toml::Value =
        toml::from_str(text).map_err(|e| format!("解析 mods.toml 失败: {}", e))?;
    let mut properties = value
        .get("properties")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .map(|(key, value)| (format!("file.{}", key), toml_value_to_string(value)))
        .collect::<HashMap<_, _>>();
    if let Some(version) = jar_version.filter(|version| !version.trim().is_empty()) {
        properties.insert("file.jarVersion".to_string(), version.to_string());
    }
    let mut out = Vec::new();
    let Some(mods) = value.get("mods").and_then(|item| item.as_array()) else {
        return Ok(out);
    };

    // Forge 与 NeoForge 的内建语言约束属于整个 JAR，需应用到每个顶层 Mod。
    let language_dependency = value
        .get("modLoader")
        .and_then(toml::Value::as_str)
        .map(normalize_mod_id)
        .filter(|id| {
            matches!(normalize_loader(loader).as_str(), "forge" | "neoforge")
                && matches!(id.as_str(), "javafml" | "lowcodefml")
        })
        .and_then(|mod_id| {
            value
                .get("loaderVersion")
                .map(|version| DependencyRequirement {
                    mod_id,
                    version_req: toml_value_to_string(version),
                    required: true,
                    alternatives: None,
                    unless: None,
                })
        });
    let dependency_table = value
        .get("dependencies")
        .and_then(|item| item.as_table())
        .cloned()
        .unwrap_or_default();

    let java_feature = if loader.eq_ignore_ascii_case("neoforge") {
        "javaVersion"
    } else {
        "java_version"
    };
    for item in mods {
        let mod_id = item
            .get("modId")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim();
        if mod_id.is_empty() {
            continue;
        }
        let mut dependencies = language_dependency.iter().cloned().collect::<Vec<_>>();
        // 新版使用 mods 条目内的 features，旧版由文件根部的 features.<modid> 提供。
        let java_requirement = item
            .get("features")
            .or_else(|| {
                value
                    .get("features")
                    .and_then(|features| features.get(mod_id))
            })
            .and_then(|features| features.get(java_feature))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            // Maven 的裸版本只表示推荐版本，不会限制可用的 Java。
            .filter(|requirement| requirement.starts_with(['[', '(']));
        if let Some(requirement) = java_requirement {
            dependencies.push(DependencyRequirement {
                mod_id: "java".to_string(),
                version_req: requirement.to_string(),
                required: true,
                alternatives: None,
                unless: None,
            });
        }
        let mut rules = LoaderRules::default();
        if let Some(dep_values) = dependency_table
            .get(mod_id)
            .and_then(|value| value.as_array())
        {
            for dep in dep_values {
                let side = dep
                    .get("side")
                    .and_then(|value| value.as_str())
                    .unwrap_or("BOTH");
                if side.eq_ignore_ascii_case("SERVER") {
                    continue;
                }
                let dep_id = dep
                    .get("modId")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim();
                if dep_id.is_empty() {
                    continue;
                }
                let kind = dep.get("type").and_then(toml::Value::as_str);
                let neoforge = loader.eq_ignore_ascii_case("neoforge");
                // 显式 NeoForge 依赖类型优先；仍兼容旧版 mandatory 布尔声明。
                let required = kind
                    .filter(|_| neoforge)
                    .map(|value| value.eq_ignore_ascii_case("required"))
                    .or_else(|| dep.get("mandatory").and_then(toml::Value::as_bool))
                    .or_else(|| kind.map(|value| value.eq_ignore_ascii_case("required")))
                    .unwrap_or(neoforge);
                let requirement = DependencyRequirement {
                    mod_id: dep_id.to_string(),
                    version_req: dep
                        .get("versionRange")
                        .map(toml_value_to_string)
                        .unwrap_or_default(),
                    required,
                    alternatives: None,
                    unless: None,
                };
                match kind
                    .filter(|_| neoforge)
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("incompatible") => rules.breaks.push(requirement),
                    Some("discouraged") => rules.discouraged.push(requirement),
                    _ => dependencies.push(requirement),
                }
            }
        }

        out.push(ModMetadata {
            file: rel_path.to_string(),
            mod_id: mod_id.to_string(),
            name: item
                .get("displayName")
                .and_then(|value| value.as_str())
                .unwrap_or(mod_id)
                .to_string(),
            version: item
                .get("version")
                .map(toml_value_to_string)
                .map(|version| resolve_forge_version_properties(&version, &properties))
                .unwrap_or_default(),
            loader: loader.to_string(),
            server_only: false,
            provides: Vec::new(),
            provided_versions: HashMap::new(),
            embedded_mods: Vec::new(),
            jarjar: None,
            rules,
            dependencies,
        });
    }

    Ok(out)
}

fn resolve_forge_version_properties(version: &str, properties: &HashMap<String, String>) -> String {
    let mut value = version.to_string();
    // 文件属性可以引用 jarVersion；限制替换轮数和展开大小，循环或未知属性保留为未解析状态。
    for _ in 0..16 {
        let mut expanded = String::new();
        let mut rest = value.as_str();
        while let Some(start) = rest.find("${") {
            let Some(end) = rest[start + 2..].find('}') else {
                break;
            };
            expanded.push_str(&rest[..start]);
            let end = start + 2 + end;
            let key = &rest[start + 2..end];
            expanded.push_str(
                properties
                    .get(key)
                    .map(String::as_str)
                    .unwrap_or(&rest[start..=end]),
            );
            rest = &rest[end + 1..];
            if expanded.len() > MAX_MOD_METADATA_SIZE as usize {
                return version.to_string();
            }
        }
        expanded.push_str(rest);
        if expanded.len() > MAX_MOD_METADATA_SIZE as usize {
            return version.to_string();
        }
        if expanded == value {
            break;
        }
        value = expanded;
    }
    value
}

fn quilt_dependency_version(value: &serde_json::Value) -> String {
    fn normalize(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::String(text) => {
                // Quilt 的裸版本使用同 major 的兼容范围，Fabric 的裸版本仍保持等值。
                let text = text.trim();
                serde_json::Value::String(
                    if text
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphanumeric())
                    {
                        format!("^{}", text)
                    } else {
                        text.to_string()
                    },
                )
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(normalize).collect())
            }
            serde_json::Value::Object(values) => serde_json::Value::Object(
                values
                    .iter()
                    .map(|(key, value)| (key.clone(), normalize(value)))
                    .collect(),
            ),
            _ => value.clone(),
        }
    }
    json_dependency_value_to_string(&normalize(value))
}

fn parse_quilt_dependency(value: &serde_json::Value) -> Option<DependencyRequirement> {
    if let Some(items) = value.as_array() {
        // Quilt 依赖的外层数组取 AND，单条内的数组和 unless 取 OR。
        return Some(DependencyRequirement {
            mod_id: String::new(),
            version_req: String::new(),
            required: true,
            alternatives: Some(items.iter().filter_map(parse_quilt_dependency).collect()),
            unless: None,
        });
    }
    let id = value.as_str().or_else(|| value["id"].as_str())?.trim();
    if id.is_empty() {
        return None;
    }
    Some(DependencyRequirement {
        mod_id: match value["group"].as_str().filter(|group| !group.is_empty()) {
            Some(group) if !id.contains(':') => format!("{}:{}", group, id),
            _ => id.to_string(),
        },
        version_req: quilt_dependency_version(&value["versions"]),
        required: !value["optional"].as_bool().unwrap_or(false),
        alternatives: None,
        unless: value
            .get("unless")
            .and_then(parse_quilt_dependency)
            .map(Box::new),
    })
}

fn collect_quilt_dependencies(value: &serde_json::Value, out: &mut Vec<DependencyRequirement>) {
    if let Some(items) = value.as_array() {
        out.extend(items.iter().filter_map(parse_quilt_dependency));
    } else if let Some(map) = value.as_object() {
        for (dep_id, version) in map {
            let version_req = if version.is_object() {
                quilt_dependency_version(&version["versions"])
            } else {
                quilt_dependency_version(version)
            };
            out.push(DependencyRequirement {
                mod_id: dep_id.to_string(),
                version_req,
                required: !version["optional"].as_bool().unwrap_or(false),
                alternatives: None,
                unless: version
                    .get("unless")
                    .and_then(parse_quilt_dependency)
                    .map(Box::new),
            });
        }
    }
}

fn requirement_is_satisfied(
    requirement: &DependencyRequirement,
    installed: &HashMap<String, Vec<String>>,
    runtime: &HashMap<String, Vec<String>>,
) -> bool {
    if requirement
        .unless
        .as_ref()
        .is_some_and(|unless| requirement_is_satisfied(unless, installed, runtime))
    {
        return true;
    }
    if let Some(alternatives) = &requirement.alternatives {
        return alternatives
            .iter()
            .any(|item| requirement_is_satisfied(item, installed, runtime));
    }
    let id = normalize_mod_id(&requirement.mod_id);
    if !requirement.required && !installed.contains_key(&id) && !runtime.contains_key(&id) {
        return true;
    }
    dependency_is_satisfied(&id, &requirement.version_req, installed, runtime)
}

fn requirement_accepts_candidate(
    requirement: &DependencyRequirement,
    provided: &HashMap<String, Vec<String>>,
) -> bool {
    // 一个候选既可能满足主前置，也可能满足 unless；选择后仍需校验它自己的依赖。
    requirement.alternatives.as_ref().is_some_and(|items| {
        items
            .iter()
            .any(|item| requirement_accepts_candidate(item, provided))
    }) || requirement
        .unless
        .as_ref()
        .is_some_and(|unless| requirement_accepts_candidate(unless, provided))
        || (!requirement.mod_id.is_empty()
            && dependency_is_satisfied(
                &normalize_mod_id(&requirement.mod_id),
                &requirement.version_req,
                provided,
                &HashMap::new(),
            ))
}

fn requirement_label(requirement: &DependencyRequirement) -> (String, String) {
    let (id, mut version) = if let Some(items) = &requirement.alternatives {
        (
            items
                .iter()
                .map(|item| {
                    let (id, version) = requirement_label(item);
                    if version.is_empty() {
                        id
                    } else {
                        format!("{} {}", id, version)
                    }
                })
                .collect::<Vec<_>>()
                .join(" 或 "),
            String::new(),
        )
    } else {
        (
            normalize_mod_id(&requirement.mod_id),
            requirement.version_req.clone(),
        )
    };
    if let Some(unless) = &requirement.unless {
        let (unless_id, unless_version) = requirement_label(unless);
        version.push_str(&format!("（除非 {} {}）", unless_id, unless_version));
    }
    (
        if id.is_empty() {
            "至少一个有效的备选前置".to_string()
        } else {
            id
        },
        version,
    )
}

fn detect_duplicates(mods: &[ModMetadata]) -> Vec<DuplicateIssue> {
    let mut grouped: HashMap<String, Vec<&ModMetadata>> = HashMap::new();
    for item in mods.iter().filter(|item| !item.rules.library_only) {
        grouped
            .entry(normalize_mod_id(&item.mod_id))
            .or_default()
            .push(item);
    }

    let mut out = Vec::new();
    for (mod_id, items) in grouped {
        let mut files = HashSet::new();
        for item in &items {
            files.insert(item.file.clone());
        }
        if files.len() <= 1 {
            continue;
        }
        out.push(DuplicateIssue {
            mod_id,
            name: items
                .first()
                .map(|item| item.name.clone())
                .unwrap_or_default(),
            files: items
                .iter()
                .map(|item| DuplicateFile {
                    file: item.file.clone(),
                    version: item.version.clone(),
                })
                .collect(),
        });
    }
    out.sort_by(|a, b| a.mod_id.cmp(&b.mod_id));
    out
}

fn detect_missing_dependencies(
    mods: &[ModMetadata],
    runtime_versions: &HashMap<String, Vec<String>>,
) -> Vec<MissingDependencyIssue> {
    fn collect_disabled(items: &[ModMetadata], out: &mut HashMap<String, Vec<String>>) {
        for item in items {
            for (id, versions) in &item.rules.environment_disabled {
                for version in versions {
                    push_identity_version(out, id, version);
                }
            }
            if item.server_only && item.loader == "fabric" {
                push_identity_version(out, &item.mod_id, &item.version);
            } else {
                collect_disabled(&item.embedded_mods, out);
            }
        }
    }
    fn soften_environment_dependencies(
        items: &mut [ModMetadata],
        present: &HashMap<String, Vec<String>>,
        disabled: &HashMap<String, Vec<String>>,
    ) {
        for item in items {
            if item.loader == "fabric"
                && item.rules.instance_loader == "fabric"
                && item.rules.fabric_schema < 2
            {
                // 与 Fabric 一致：存在任何可用候选时仍严格检查，只软化匹配的环境禁用版本。
                item.dependencies.retain(|dep| {
                    let id = normalize_mod_id(&dep.mod_id);
                    present.contains_key(&id)
                        || !disabled.get(&id).is_some_and(|versions| {
                            versions.iter().any(|version| {
                                version_matches_requirement(version, &dep.version_req)
                            })
                        })
                });
            }
            soften_environment_dependencies(&mut item.embedded_mods, present, disabled);
        }
    }
    fn flatten_candidates(
        items: &[ModMetadata],
        parent: Option<usize>,
        candidates: &mut Vec<EmbeddedDependencyCandidate>,
    ) {
        for item in items {
            if item.server_only {
                continue;
            }
            let index = candidates.len();
            let mut metadata = item.clone();
            metadata.embedded_mods.clear();
            candidates.push(EmbeddedDependencyCandidate {
                index,
                metadata,
                parent: (item.loader == "fabric" && item.rules.instance_loader != "quilt")
                    .then_some(parent)
                    .flatten(),
            });
            flatten_candidates(&item.embedded_mods, Some(index), candidates);
        }
    }
    let mut candidates = Vec::new();
    let mut roots: Vec<_> = mods
        .iter()
        .filter(|item| !item.server_only)
        .cloned()
        .collect();
    let mut disabled = HashMap::new();
    collect_disabled(mods, &mut disabled);
    let present = collect_provided_mod_versions(&roots);
    let mut connector_runtime;
    let runtime_versions = if roots.first().is_some_and(|root| {
        has_active_connector(&roots, &root.rules.instance_loader)
    }) && !runtime_versions.contains_key("fabricloader") && !present.contains_key("fabricloader")
    {
        // 已启用的 Connector 提供 Fabric Loader 身份。没有真实版本证据时保留未知。
        connector_runtime = runtime_versions.clone();
        push_identity_version(&mut connector_runtime, "fabricloader", "");
        push_identity_version(&mut connector_runtime, "fabric-loader", "");
        &connector_runtime
    } else {
        runtime_versions
    };
    soften_environment_dependencies(&mut roots, &present, &disabled);
    for root in &mut roots {
        flatten_candidates(&root.embedded_mods, None, &mut candidates);
        root.embedded_mods.clear();
    }
    candidates.sort_by(|left, right| {
        normalize_mod_id(&left.metadata.mod_id)
            .cmp(&normalize_mod_id(&right.metadata.mod_id))
            .then_with(|| {
                compare_semantic_versions(&right.metadata.version, &left.metadata.version)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| left.metadata.file.cmp(&right.metadata.file))
    });
    // JarJar 先按 Maven 坐标和所有范围择一，再检查该候选的依赖。
    let mut jarjar_candidates: Vec<_> = candidates
        .iter()
        .filter(|candidate| candidate.metadata.jarjar.is_some())
        .map(|candidate| candidate.metadata.clone())
        .collect();
    let mut issues = select_jarjar_candidates(&mut roots, &mut jarjar_candidates);
    candidates.retain(|candidate| candidate.metadata.jarjar.is_none());
    // Fabric/Quilt 候选按需选择；总节点预算阻止交叉依赖制造指数级搜索。
    let mut remaining = 4096usize;
    issues.extend(resolve_embedded_dependency_issues(
        &roots,
        &HashSet::new(),
        &candidates,
        runtime_versions,
        &mut remaining,
    ));
    issues
}

/// 索引标识实际的内嵌来源，不能仅凭相同 modId 或版本替换其父包。
struct EmbeddedDependencyCandidate {
    index: usize,
    metadata: ModMetadata,
    parent: Option<usize>,
}

fn select_embedded_candidate(
    candidate: &EmbeddedDependencyCandidate,
    candidates: &[EmbeddedDependencyCandidate],
    selected: &mut Vec<ModMetadata>,
    selected_candidates: &mut HashSet<usize>,
) -> bool {
    if selected_candidates.contains(&candidate.index) {
        return true;
    }
    if let Some(parent) = candidate.parent {
        let Some(parent) = candidates.iter().find(|item| item.index == parent) else {
            return false;
        };
        if !select_embedded_candidate(parent, candidates, selected, selected_candidates) {
            return false;
        }
    }
    if selected
        .iter()
        .any(|item| normalize_mod_id(&item.mod_id) == normalize_mod_id(&candidate.metadata.mod_id))
    {
        return false;
    }
    // Fabric 内嵌候选只有在父包已选时生效，父来源参与回溯。
    selected.push(candidate.metadata.clone());
    selected_candidates.insert(candidate.index);
    true
}

fn select_jarjar_candidates(
    selected: &mut Vec<ModMetadata>,
    candidates: &mut Vec<ModMetadata>,
) -> Vec<MissingDependencyIssue> {
    let mut grouped: std::collections::BTreeMap<String, Vec<&ModMetadata>> =
        std::collections::BTreeMap::new();
    for candidate in candidates.iter() {
        if let Some(jarjar) = &candidate.jarjar {
            grouped
                .entry(jarjar.identifier.clone())
                .or_default()
                .push(candidate);
        }
    }
    let mut issues = Vec::new();
    for (identifier, mut choices) in grouped {
        choices.sort_by(|left, right| {
            let left = left.jarjar.as_ref().unwrap();
            let right = right.jarjar.as_ref().unwrap();
            compare_maven_versions(&right.artifact_version, &left.artifact_version)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.path.cmp(&right.path))
        });
        let winner = choices.iter().find(|candidate| {
            let version = &candidate.jarjar.as_ref().unwrap().artifact_version;
            choices.iter().all(|other| {
                version_matches_requirement(version, &other.jarjar.as_ref().unwrap().version_req)
            })
        });
        if let Some(winner) = winner {
            let winning_path = &winner.jarjar.as_ref().unwrap().path;
            let winning_file = &winner.file;
            // 同一 JAR 可以声明多个 Mod；选中 JAR 时必须一起检查，顶层同身份文件优先。
            for item in &choices {
                if &item.jarjar.as_ref().unwrap().path == winning_path
                    && &item.file == winning_file
                    && !selected.iter().any(|root| {
                        normalize_mod_id(&root.mod_id) == normalize_mod_id(&item.mod_id)
                    })
                {
                    selected.push((*item).clone());
                }
            }
        } else if let Some(first) = choices.first() {
            let ranges: std::collections::BTreeSet<_> = choices
                .iter()
                .map(|item| item.jarjar.as_ref().unwrap().version_req.as_str())
                .collect();
            issues.push(MissingDependencyIssue {
                file: first.file.clone(),
                mod_id: first.mod_id.clone(),
                mod_name: first.name.clone(),
                dependency_id: format!("JarJar {}", identifier),
                version_req: ranges.into_iter().collect::<Vec<_>>().join(" 且 "),
                requirement: None,
            });
        }
    }
    candidates.retain(|item| item.jarjar.is_none());
    issues
}

fn resolve_embedded_dependency_issues(
    selected: &[ModMetadata],
    selected_candidates: &HashSet<usize>,
    candidates: &[EmbeddedDependencyCandidate],
    runtime: &HashMap<String, Vec<String>>,
    remaining: &mut usize,
) -> Vec<MissingDependencyIssue> {
    let selected_ids: HashSet<_> = selected
        .iter()
        .map(|item| normalize_mod_id(&item.mod_id))
        .collect();
    if let Some(required) = candidates.iter().find(|candidate| {
        candidate.metadata.rules.load_type == "always"
            && !selected_ids.contains(&normalize_mod_id(&candidate.metadata.mod_id))
    }) {
        // ALWAYS 约束作用于整个 ID 的候选组；允许回退到同 ID 的其他兼容版本。
        let id = normalize_mod_id(&required.metadata.mod_id);
        let mut best = None;
        for candidate in candidates
            .iter()
            .filter(|candidate| normalize_mod_id(&candidate.metadata.mod_id) == id)
        {
            if *remaining == 0 {
                break;
            }
            *remaining -= 1;
            let mut next = selected.to_vec();
            let mut next_candidates = selected_candidates.clone();
            if !select_embedded_candidate(candidate, candidates, &mut next, &mut next_candidates) {
                continue;
            }
            let issues = resolve_embedded_dependency_issues(
                &next,
                &next_candidates,
                candidates,
                runtime,
                remaining,
            );
            if issues.is_empty() {
                return issues;
            }
            if best
                .as_ref()
                .is_none_or(|previous: &Vec<MissingDependencyIssue>| issues.len() < previous.len())
            {
                best = Some(issues);
            }
        }
        return best.unwrap_or_else(|| {
            vec![MissingDependencyIssue {
                file: required.metadata.file.clone(),
                mod_id: required.metadata.mod_id.clone(),
                mod_name: required.metadata.name.clone(),
                dependency_id: id,
                version_req: "必须选择一个可加载的内嵌版本".to_string(),
                requirement: None,
            }]
        });
    }
    let missing = detect_selected_missing_dependencies(selected, runtime);
    if missing.is_empty() || *remaining == 0 {
        return missing;
    }
    *remaining -= 1;
    let selected_ids: HashSet<_> = selected
        .iter()
        .map(|item| normalize_mod_id(&item.mod_id))
        .collect();
    for issue in &missing {
        let choices: Vec<_> = candidates
            .iter()
            .filter(|candidate| {
                !selected_ids.contains(&normalize_mod_id(&candidate.metadata.mod_id))
                    && issue.requirement.as_ref().is_some_and(|requirement| {
                        requirement_accepts_candidate(
                            requirement,
                            &collect_provided_mod_versions(std::slice::from_ref(
                                &candidate.metadata,
                            )),
                        )
                    })
            })
            .collect();
        if choices.is_empty() {
            continue;
        }
        let mut best = None;
        for candidate in choices {
            let mut next = selected.to_vec();
            let mut next_candidates = selected_candidates.clone();
            if !select_embedded_candidate(candidate, candidates, &mut next, &mut next_candidates) {
                continue;
            }
            let issues = resolve_embedded_dependency_issues(
                &next,
                &next_candidates,
                candidates,
                runtime,
                remaining,
            );
            if issues.is_empty() {
                return issues;
            }
            if best
                .as_ref()
                .is_none_or(|previous: &Vec<MissingDependencyIssue>| issues.len() < previous.len())
            {
                best = Some(issues);
            }
            if *remaining == 0 {
                break;
            }
        }
        return best.unwrap_or(missing);
    }
    missing
}

fn detect_selected_missing_dependencies(
    mods: &[ModMetadata],
    runtime_versions: &HashMap<String, Vec<String>>,
) -> Vec<MissingDependencyIssue> {
    let installed = collect_provided_mod_versions(mods);
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for item in mods {
        for dep in &item.dependencies {
            if requirement_is_satisfied(dep, &installed, runtime_versions) {
                continue;
            }
            let (dep_id, version_req) = requirement_label(dep);
            let key = format!("{}:{}:{}", item.file, item.mod_id, dep_id);
            if !seen.insert(key) {
                continue;
            }
            out.push(MissingDependencyIssue {
                file: item.file.clone(),
                mod_id: item.mod_id.clone(),
                mod_name: item.name.clone(),
                dependency_id: dep_id,
                version_req,
                requirement: Some(dep.clone()),
            });
        }
        for conflict in &item.rules.breaks {
            if !break_requirement_matches(conflict, &installed, runtime_versions) {
                continue;
            }
            let (id, version) = requirement_label(conflict);
            out.push(MissingDependencyIssue {
                file: item.file.clone(),
                mod_id: item.mod_id.clone(),
                mod_name: item.name.clone(),
                dependency_id: format!("与 {} 冲突", id.replace(" 或 ", " 且 ")),
                version_req: version,
                requirement: break_exception_requirement(conflict),
            });
        }
    }
    let mut provided_by: HashMap<String, Vec<&ModMetadata>> = HashMap::new();
    for item in mods
        .iter()
        .filter(|item| matches!(item.loader.as_str(), "fabric" | "quilt"))
    {
        // 主 ID 和 provides 共用身份空间，不能让两个已选 Mod 同时占用同一个 ID。
        let primary = normalize_mod_id(&item.mod_id);
        if !primary.is_empty() {
            provided_by.entry(primary.clone()).or_default().push(item);
        }
        for alias in &item.provides {
            let alias = normalize_mod_id(alias);
            if !alias.is_empty() && alias != primary {
                provided_by.entry(alias).or_default().push(item);
            }
        }
    }
    for (alias, providers) in provided_by {
        let identities: HashSet<_> = providers
            .iter()
            .map(|item| normalize_mod_id(&item.mod_id))
            .collect();
        if identities.len() > 1 {
            for item in providers {
                out.push(MissingDependencyIssue {
                    file: item.file.clone(),
                    mod_id: item.mod_id.clone(),
                    mod_name: item.name.clone(),
                    dependency_id: alias.clone(),
                    version_req: "不得由多个模组同时提供".to_string(),
                    requirement: None,
                });
            }
        }
    }
    out.sort_by(|a, b| a.dependency_id.cmp(&b.dependency_id));
    out
}

fn discouraged_dependency_warnings(
    mods: &[ModMetadata],
    runtime: &HashMap<String, Vec<String>>,
) -> Vec<AnalyzeWarning> {
    if !mods.iter().any(|item| !item.rules.discouraged.is_empty()) {
        return Vec::new();
    }
    let installed = collect_provided_mod_versions(mods);
    let mut warnings = Vec::new();
    for item in mods.iter().filter(|item| !item.server_only) {
        for conflict in &item.rules.discouraged {
            if break_requirement_matches(conflict, &installed, runtime) {
                let (id, version) = requirement_label(conflict);
                warnings.push(AnalyzeWarning {
                    file: item.file.clone(),
                    message: format!("{} 不建议与 {} {} 一同运行", item.name, id, version),
                });
            }
        }
    }
    warnings
}

fn break_requirement_matches(
    requirement: &DependencyRequirement,
    installed: &HashMap<String, Vec<String>>,
    runtime: &HashMap<String, Vec<String>>,
) -> bool {
    if requirement
        .unless
        .as_ref()
        .is_some_and(|unless| requirement_is_satisfied(unless, installed, runtime))
    {
        return false;
    }
    if let Some(items) = &requirement.alternatives {
        // Quilt breaks 的组合数组是 AND；depends 与 unless 的组合数组仍是 OR。
        return !items.is_empty()
            && items
                .iter()
                .all(|item| break_requirement_matches(item, installed, runtime));
    }
    let id = normalize_mod_id(&requirement.mod_id);
    runtime.get(&id).or_else(|| installed.get(&id)).is_some_and(|versions| {
        versions_satisfy_requirement(versions, &requirement.version_req)
    })
}

fn break_exception_requirement(
    requirement: &DependencyRequirement,
) -> Option<DependencyRequirement> {
    let mut exceptions: Vec<_> = requirement.unless.as_deref().cloned().into_iter().collect();
    if let Some(items) = &requirement.alternatives {
        exceptions.extend(items.iter().filter_map(break_exception_requirement));
    }
    match exceptions.len() {
        0 => None,
        1 => exceptions.pop(),
        _ => Some(DependencyRequirement {
            mod_id: String::new(),
            version_req: String::new(),
            required: true,
            alternatives: Some(exceptions),
            unless: None,
        }),
    }
}

fn collect_provided_mod_versions(mods: &[ModMetadata]) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    for item in mods {
        if item.server_only {
            continue;
        }
        for (id, versions) in collect_provided_mod_versions(&item.embedded_mods) {
            push_identity_version(&mut out, &id, "");
            for version in versions {
                push_identity_version(&mut out, &id, &version);
            }
        }
        if item.rules.library_only {
            continue;
        }
        push_identity_version(&mut out, &item.mod_id, &item.version);
        if !item.rules.group.is_empty() {
            push_identity_version(
                &mut out,
                &format!("{}:{}", item.rules.group, item.mod_id),
                &item.version,
            );
        }
        for (id, versions) in &item.provided_versions {
            if id.contains(':') {
                for version in versions {
                    push_identity_version(&mut out, id, version);
                }
            }
        }
        for provided in &item.provides {
            if let Some(versions) = item.provided_versions.get(&normalize_mod_id(provided)) {
                push_identity_version(&mut out, provided, "");
                for version in versions {
                    push_identity_version(&mut out, provided, version);
                }
            } else {
                push_identity_version(&mut out, provided, &item.version);
            }
        }
    }
    out
}

fn push_identity_version(versions: &mut HashMap<String, Vec<String>>, mod_id: &str, version: &str) {
    let mod_id = normalize_mod_id(mod_id);
    if mod_id.is_empty() {
        return;
    }
    let values = versions.entry(mod_id).or_default();
    let version = version.trim();
    if !version.is_empty() && !values.iter().any(|value| value == version) {
        values.push(version.to_string());
    }
}

fn has_active_connector(mods: &[ModMetadata], instance_loader: &str) -> bool {
    if !matches!(
        instance_loader,
        "forge" | "neoforge" | LEGACY_NEOFORGE_CONTEXT
    ) {
        return false;
    }
    // Connector 必须来自当前原生 Loader，不能被装错环境的描述符误启用。
    mods.iter()
        .filter(|item| {
            !item.server_only && loader_is_compatible(instance_loader, &item.loader, false)
        })
        .any(|item| {
            std::iter::once(&item.mod_id)
                .chain(item.provides.iter())
                .any(|id| {
                    matches!(
                        normalize_mod_id(id).as_str(),
                        "connectormod" | "connector" | "connector-mod"
                    )
                })
        })
}

fn select_active_metadata(mods: &[ModMetadata], instance_loader: &str) -> Vec<ModMetadata> {
    select_metadata_for_environment(mods, instance_loader, false)
}

fn select_metadata_for_environment(
    mods: &[ModMetadata],
    instance_loader: &str,
    retain_environment: bool,
) -> Vec<ModMetadata> {
    let instance_loader = normalize_loader(instance_loader);
    let connector_enabled = has_active_connector(mods, &instance_loader);
    let mut preferred = HashMap::<&str, u8>::new();
    let priority = |item: &ModMetadata| {
        let mod_loader = normalize_loader(&item.loader);
        if !loader_is_compatible(&instance_loader, &mod_loader, connector_enabled) {
            return None;
        }
        if instance_loader == LEGACY_NEOFORGE_CONTEXT {
            Some(match mod_loader.as_str() {
                "forge" | LEGACY_NEOFORGE_CONTEXT => 0,
                "neoforge" => 1,
                _ => 2,
            })
        } else {
            Some(if mod_loader == instance_loader { 0 } else { 1 })
        }
    };
    for item in mods {
        if let Some(rank) = priority(item) {
            let best = preferred.entry(&item.file).or_insert(rank);
            *best = (*best).min(rank);
        }
    }
    let mut disabled = HashMap::new();
    if instance_loader == "fabric" {
        for item in mods.iter().filter(|item| {
            item.server_only
                && priority(item)
                    .is_some_and(|rank| preferred.get(item.file.as_str()) == Some(&rank))
        }) {
            push_identity_version(&mut disabled, &item.mod_id, &item.version);
        }
    }
    mods.iter()
        .filter(|item| {
            // 原生描述符的环境限制同样优先，不能借同包备用描述符重新启用服务端 Mod。
            (!item.server_only || retain_environment)
                && priority(item)
                    .is_some_and(|rank| preferred.get(item.file.as_str()) == Some(&rank))
        })
        .map(|item| {
            let mut item = item.clone();
            set_instance_loader(std::slice::from_mut(&mut item), &instance_loader);
            for (id, versions) in &disabled {
                for version in versions {
                    push_identity_version(&mut item.rules.environment_disabled, id, version);
                }
            }
            item
        })
        .collect()
}

fn detect_loader_mismatches(
    mods: &[ModMetadata],
    instance_loader: &str,
) -> Vec<LoaderMismatchIssue> {
    let instance_loader = instance_loader.trim().to_lowercase();
    if instance_loader.is_empty() || instance_loader == "vanilla" {
        return Vec::new();
    }
    let connector_enabled = has_active_connector(mods, &instance_loader);
    let compatible_files: HashSet<String> = mods
        .iter()
        .filter(|item| loader_is_compatible(&instance_loader, &item.loader, connector_enabled))
        .map(|item| item.file.clone())
        .collect();

    let mut out = Vec::new();
    let mut reported_files = HashSet::new();
    for item in mods {
        if item.server_only
            || compatible_files.contains(&item.file)
            || !reported_files.insert(item.file.clone())
        {
            continue;
        }
        out.push(LoaderMismatchIssue {
            file: item.file.clone(),
            mod_id: item.mod_id.clone(),
            mod_name: item.name.clone(),
            mod_loader: item.loader.clone(),
            instance_loader: if instance_loader == LEGACY_NEOFORGE_CONTEXT {
                "neoforge".to_string()
            } else {
                instance_loader.clone()
            },
        });
    }
    out
}

fn loader_is_compatible(instance_loader: &str, mod_loader: &str, connector_enabled: bool) -> bool {
    let mod_loader = mod_loader.trim().to_lowercase();
    match instance_loader {
        "fabric" => mod_loader == "fabric",
        "quilt" => mod_loader == "quilt" || mod_loader == "fabric",
        "forge" => mod_loader == "forge" || (connector_enabled && mod_loader == "fabric"),
        "neoforge" => mod_loader == "neoforge" || (connector_enabled && mod_loader == "fabric"),
        LEGACY_NEOFORGE_CONTEXT => {
            matches!(
                mod_loader.as_str(),
                "neoforge" | "forge" | LEGACY_NEOFORGE_CONTEXT
            ) || (connector_enabled && mod_loader == "fabric")
        }
        _ => true,
    }
}

/// Fabric 只暴露规范化后的 Minecraft 身份，不能另加原始 ID 放行不兼容依赖。
fn insert_fabric_minecraft_version(
    versions: &mut HashMap<String, Vec<String>>,
    mc_version: &str,
    minecraft_jar: Option<&Path>,
) {
    let raw = mc_version.trim();
    let release = minecraft_jar.and_then(|path| read_minecraft_release_target(path, raw));
    let normalized = normalize_fabric_minecraft_version(raw, release.as_deref());
    push_identity_version(versions, "minecraft", &normalized);
}

/// 只读取实际客户端的有界元数据，拒绝其他版本或异常 JAR 的目标版本提示。
fn read_minecraft_release_target(path: &Path, mc_version: &str) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_MOD_JAR_SIZE {
        return None;
    }
    let mut archive = zip::ZipArchive::new(file).ok()?;
    if archive.len() > MAX_RUNTIME_ARCHIVE_ENTRIES {
        return None;
    }
    let entry = archive.by_name("version.json").ok()?;
    const MAX_VERSION_JSON_SIZE: u64 = 64 * 1024;
    if entry.size() > MAX_VERSION_JSON_SIZE {
        return None;
    }
    let mut bytes = Vec::new();
    entry
        .take(MAX_VERSION_JSON_SIZE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_VERSION_JSON_SIZE {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if !["id", "name"].iter().any(|key| {
        json[*key]
            .as_str()
            .is_some_and(|value| value.split(" / ").next().unwrap_or(value).trim() == mc_version)
    }) {
        return None;
    }
    let release = json["release_target"].as_str()?.trim();
    minecraft_release_components(release)?;
    Some(release.to_string())
}

fn minecraft_release_components(value: &str) -> Option<Vec<u64>> {
    let components = value
        .split('.')
        .map(|part| {
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse::<u64>().ok())
                .flatten()
        })
        .collect::<Option<Vec<_>>>()?;
    (components.len() >= 2 && components.len() <= 3).then_some(components)
}

fn normalize_fabric_minecraft_version(raw: &str, release_target: Option<&str>) -> String {
    // 与 Fabric McVersionLookup 保持一致；未识别版本保留原 ID，不能推测未来正式版。
    for suffix in [
        "_unobfuscated",
        " Unobfuscated",
        "_Unobfuscated",
        " unobfuscated",
    ] {
        if let Some(base) = raw.strip_suffix(suffix) {
            let normalized = normalize_fabric_minecraft_version(base, release_target);
            if parse_semantic_version(&normalized).is_some() && !normalized.contains('+') {
                return format!("{normalized}+unobfuscated");
            }
            return raw.to_string();
        }
    }
    let special = match raw {
        "24w14potato" => Some("1.20.5-alpha.24.12.potato"),
        "25w14craftmine" => Some("1.21.6-alpha.25.14.craftmine"),
        _ => None,
    };
    if let Some(special) = special {
        return special.to_string();
    }
    let snapshot = raw.strip_prefix("Snapshot ").unwrap_or(raw);
    if let Some((year, rest)) = snapshot.split_once('w') {
        if let Some(letter) = rest
            .as_bytes()
            .last()
            .copied()
            .filter(u8::is_ascii_lowercase)
        {
            let week = &rest[..rest.len() - 1];
            if year.len() == 2
                && year.bytes().all(|byte| byte.is_ascii_digit())
                && !week.is_empty()
                && week.bytes().all(|byte| byte.is_ascii_digit())
            {
                if let (Ok(year), Ok(week)) = (year.parse::<u32>(), week.parse::<u32>()) {
                    if (1..=53).contains(&week) {
                        let release = release_target
                            .filter(|value| minecraft_release_components(value).is_some())
                            .or_else(|| known_minecraft_snapshot_release(year, week));
                        if let Some(release) = release {
                            return format!("{release}-alpha.{year}.{week}.{}", letter as char);
                        }
                    }
                }
            }
        }
    }
    for (separator, kind) in [
        ("-snapshot-", "alpha"),
        ("-pre-", "pre"),
        ("-rc-", "rc"),
        ("-pre", "pre"),
        (" Pre-Release ", "pre"),
        (" Pre-release ", "pre"),
        ("-rc", "rc"),
        (" Release Candidate ", "rc"),
        (" RC", "rc"),
    ] {
        let Some((release, build)) = raw.split_once(separator) else {
            continue;
        };
        let Some(components) = minecraft_release_components(release) else {
            continue;
        };
        if build.is_empty() || !build.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(mut build) = build.parse::<u64>() else {
            continue;
        };
        // 26.x 采用日期版本的独立 pre/rc 语义；旧版即使带分隔符仍按 Loader 旧规则处理。
        let date_based =
            components[0] >= 26 && matches!(separator, "-snapshot-" | "-pre-" | "-rc-");
        if date_based && !(10..=99).contains(&components[0]) {
            continue;
        }
        let kind = if date_based {
            kind
        } else if kind == "pre" {
            if compare_semantic_versions(release, "1.16").is_some_and(|order| !order.is_gt()) {
                "rc"
            } else {
                "beta"
            }
        } else {
            if release == "1.16" && kind == "rc" {
                let Some(adjusted) = build.checked_add(8) else {
                    return raw.to_string();
                };
                build = adjusted;
            }
            kind
        };
        return format!("{release}-{kind}.{build}");
    }
    raw.to_string()
}

/// 客户端无法提供版本时，回退到有界的历史映射。
fn known_minecraft_snapshot_release(year: u32, week: u32) -> Option<&'static str> {
    Some(match (year, week) {
        (26, 14) => "26.1.1",
        (25, 41..=53) => "1.21.11",
        (25, 31..=37) => "1.21.9",
        (25, 15..=21) => "1.21.6",
        (25, 2..=10) => "1.21.5",
        (24, 44..=53) => "1.21.4",
        (24, 33..=40) => "1.21.2",
        (24, 18..=21) => "1.21",
        (23, 51..=53) | (24, 1..=14) => "1.20.5",
        (23, 40..=46) => "1.20.3",
        (23, 31..=35) => "1.20.2",
        (23, 12..=18) => "1.20",
        (23, 1..=7) => "1.19.4",
        (22, 42..=53) => "1.19.3",
        (22, 24) => "1.19.1",
        (22, 11..=19) => "1.19",
        (22, 3..=7) => "1.18.2",
        (21, 37..=44) => "1.18",
        (20, 45..=53) | (21, 1..=20) => "1.17",
        (20, 27..=30) => "1.16.2",
        (20, 6..=22) => "1.16",
        (19, 34..=53) => "1.15",
        (18, 43..=53) | (19, 1..=14) => "1.14",
        (18, 30..=33) => "1.13.1",
        (17, 43..=53) | (18, 1..=22) => "1.13",
        (17, 31) => "1.12.1",
        (17, 6..=18) => "1.12",
        (16, 50) => "1.11.1",
        (16, 32..=44) => "1.11",
        (16, 20..=21) => "1.10",
        (16, 14..=15) => "1.9.3",
        (15, 31..=53) | (16, 1..=7) => "1.9",
        (14, 2..=34) => "1.8",
        (13, 47..=49) => "1.7.3",
        (13, 36..=43) => "1.7",
        (13, 16..=26) => "1.6",
        (13, 11..=12) => "1.5.1",
        (13, 1..=10) => "1.5",
        (12, 49..=50) => "1.4.6",
        (12, 32..=42) => "1.4",
        (12, 15..=30) => "1.3",
        (12, 3..=8) => "1.2",
        (11, 47..=53) | (12, 1) => "1.1",
        _ => return None,
    })
}

#[cfg(test)]
fn detect_instance_runtime_versions(
    game_root: &Path,
    safe_name: &str,
    mc_version: &str,
    loader: &str,
    java_major: Option<u32>,
) -> HashMap<String, Vec<String>> {
    let java_version = java_major.map(|major| major.to_string());
    detect_instance_runtime_versions_for_java(
        game_root,
        safe_name,
        mc_version,
        loader,
        java_version.as_deref(),
        None,
    )
}

fn detect_instance_runtime_versions_for_java(
    game_root: &Path,
    safe_name: &str,
    mc_version: &str,
    loader: &str,
    java_version: Option<&str>,
    java_arch: Option<&str>,
) -> HashMap<String, Vec<String>> {
    let mut versions = HashMap::new();
    let mut detected_mc = mc_version.trim().to_string();
    let mut declared_loader_version = None;
    let mut fallback_json = None;
    let mut current = safe_name.to_string();
    let mut visited = HashSet::new();

    for _ in 0..16 {
        let Ok(current_safe) = safe_path_name(&current, "继承版本名") else {
            break;
        };
        if !visited.insert(current_safe.clone()) {
            break;
        }
        let json_path =
            version_dir(game_root, &current_safe).join(format!("{}.json", current_safe));
        let Ok(data) = std::fs::read_to_string(json_path) else {
            break;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&data) else {
            break;
        };

        if detected_mc.is_empty() {
            detected_mc = ["clientVersion", "mcVersion"]
                .iter()
                .find_map(|key| json[*key].as_str())
                .unwrap_or_default()
                .to_string();
        }
        if declared_loader_version.is_none() {
            declared_loader_version = json["loaderVersion"]
                .as_str()
                .or_else(|| json["loader_version"].as_str())
                .or_else(|| json["loader"]["version"].as_str())
                .map(str::to_string);
        }
        if fallback_json.is_none() {
            fallback_json = Some(json.clone());
        }

        let Some(parent) = json["inheritsFrom"]
            .as_str()
            .filter(|value| !value.is_empty())
        else {
            break;
        };
        current = parent.to_string();
    }

    // 复用启动配置的继承覆盖结果，避免父库旧版本让不兼容依赖被任意版本匹配放行。
    let mut language_versions = HashMap::new();
    let mut language_budget = ModArchiveBudget::default();
    let merged = match java_arch {
        Some(architecture) => {
            crate::instance::load_merged_version_json_for_launch(game_root, safe_name, architecture)
        }
        None => crate::instance::load_merged_version_json(game_root, safe_name),
    }
    .ok();
    let minecraft_jar = merged.as_ref().map(|merged| {
        crate::instance::version_jar_path(
            &version_dir(game_root, &merged.jar_version),
            &merged.jar_version,
        )
    });
    let runtime_json = merged.map(|merged| merged.json).or(fallback_json);
    let legacy_neoforge = loader == LEGACY_NEOFORGE_CONTEXT
        || crate::mod_download::legacy_neoforge_uses_forge_mods(loader, &detected_mc);
    let normalized_loader = if legacy_neoforge {
        "forge".to_string()
    } else {
        normalize_loader(loader)
    };
    if let Some(libraries) = runtime_json
        .as_ref()
        .and_then(|json| json["libraries"].as_array())
    {
        for library in libraries {
            let rules = library.get("rules");
            let allowed = match java_arch {
                Some(architecture) => crate::instance::version_rules_allowed(rules, architecture),
                None => runtime_library_rules_allowed(rules),
            };
            if !allowed {
                continue;
            }
            if let Some(name) = library["name"].as_str() {
                collect_loader_version_from_library(
                    &mut versions, name, &detected_mc, &normalized_loader,
                );
                if matches!(normalized_loader.as_str(), "forge" | "neoforge") {
                    for (id, version) in
                        read_builtin_language_versions(game_root, library, &mut language_budget)
                    {
                        language_versions.insert(id, vec![version]);
                    }
                }
            }
        }
    }

    if !detected_mc.is_empty() && matches!(normalized_loader.as_str(), "fabric" | "quilt") {
        insert_fabric_minecraft_version(&mut versions, &detected_mc, minecraft_jar.as_deref());
    } else {
        push_identity_version(&mut versions, "minecraft", &detected_mc);
    }
    // 推荐的 Java 版本不参与比较，运行环境存在但实际版本可能尚未探测。
    push_identity_version(&mut versions, "java", java_version.unwrap_or_default());
    let loader_identity = match normalized_loader.as_str() {
        "fabric" => "fabricloader",
        "quilt" => "quilt_loader",
        other => other,
    };
    if !versions.contains_key(loader_identity) {
        // 只有缺少当前加载器的有效库依据时才采用声明值，防止旧字段重新混入。
        if let Some(loader_version) = declared_loader_version {
            if legacy_neoforge {
                if let Some(version) = legacy_neoforge_forge_version(&loader_version) {
                    insert_loader_runtime_aliases(&mut versions, "forge", version);
                }
            } else {
                insert_loader_runtime_aliases(&mut versions, loader, &loader_version);
            }
        }
    }
    if !versions.contains_key(loader_identity) {
        insert_loader_runtime_aliases(&mut versions, &normalized_loader, "");
    }
    // Quilt 的 Fabric 兼容层提供 Fabric Loader 身份，但版本需由实际库声明。
    if normalized_loader == "quilt" {
        versions.entry("fabricloader".to_string()).or_default();
        versions.entry("fabric-loader".to_string()).or_default();
    }
    for (id, values) in language_versions {
        versions.insert(id.to_string(), values);
    }
    // Forge 对 1.19.2 的 Java 语言加载器保留 1.19.1 的 42 兼容范围，lowcode 不适用。
    if loader.eq_ignore_ascii_case("forge")
        && detected_mc == "1.19.2"
        && versions.get("javafml").is_some_and(|values| {
            values
                .iter()
                .any(|version| version.split(['.', '-']).next() == Some("43"))
        })
    {
        push_identity_version(&mut versions, "javafml", "42");
    }
    versions
}

fn read_builtin_language_versions(
    game_root: &Path,
    library: &serde_json::Value,
    budget: &mut ModArchiveBudget,
) -> Vec<(&'static str, String)> {
    let mut read = || -> Option<Vec<(&'static str, String)>> {
        let coordinate = library["name"].as_str()?;
        let parts = coordinate.split(':').collect::<Vec<_>>();
        let (artifact, package_root, generated_client) = match parts.as_slice() {
            ["net.minecraftforge" | "net.neoforged", artifact @ ("javafmllanguage" | "lowcodelanguage"), _, ..] => {
                (*artifact, "net/minecraftforge/fml", None)
            }
            ["net.minecraftforge" | "net.neoforged", "forge", _, "client"] => {
                ("forge", "net/minecraftforge/fml", None)
            }
            // 官方配置由 fmlloader 指向同版本 processor 产物，不能扫描其他版本的 client。
            [group @ ("net.minecraftforge" | "net.neoforged"), "fmlloader", version] => (
                "forge",
                "net/minecraftforge/fml",
                Some(format!("{group}:forge:{version}:client")),
            ),
            // FML 1.x 分装语言库，2.x 起合并进 loader；语言版本需按提供者的实际规则读取。
            ["net.neoforged.fancymodloader", artifact @ ("loader" | "language-java" | "language-lowcode"), _, ..] =>
            {
                let artifact = match *artifact {
                    "language-java" => "javafmllanguage",
                    "language-lowcode" => "lowcodelanguage",
                    _ => "loader",
                };
                (artifact, "net/neoforged/fml", None)
            }
            _ => return None,
        };
        let relative = if let Some(client) = generated_client {
            crate::installer::maven_name_to_path(&client)
        } else {
            library["downloads"]["artifact"]["path"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| crate::installer::maven_name_to_path(coordinate))
        };
        let path = crate::instance::libraries_dir(game_root)
            .join(crate::installer::safe_maven_path(&relative).ok()?);
        let file = std::fs::File::open(&path).ok()?;
        if file.metadata().ok()?.len() > MAX_MOD_JAR_SIZE {
            return None;
        }
        let mut archive = zip::ZipArchive::new(file).ok()?;
        // client 含游戏本体，只限目录和实际读取的 Manifest，不套普通 Mod 的条目上限。
        if archive.len() > MAX_RUNTIME_ARCHIVE_ENTRIES {
            return None;
        }
        budget.archive_entries = budget.archive_entries.checked_add(archive.len())?;
        if budget.archive_entries > budget.max_archive_entries {
            return None;
        }
        let manifest = read_zip_text(&mut archive, "META-INF/MANIFEST.MF").ok()??;
        let module_version = if artifact == "loader" {
            // FML 3.x 中途改用模块版本，读取实际辅助类，不能按 NeoForge 或构建号猜分界。
            let mut entry = archive
                .by_name("net/neoforged/fml/loading/JarVersionLookupHandler.class")
                .ok()?;
            if entry.size() > MAX_MOD_METADATA_SIZE {
                return None;
            }
            budget.expanded_size = budget.expanded_size.checked_add(entry.size())?;
            if budget.expanded_size > budget.max_expanded_size {
                return None;
            }
            let mut bytes = Vec::new();
            (&mut entry)
                .take(MAX_MOD_METADATA_SIZE + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() as u64 > MAX_MOD_METADATA_SIZE {
                return None;
            }
            fml_uses_module_version(&bytes)?
        } else {
            false
        };
        let automatic_version = if module_version {
            // 官方 FML 使用自动模块；遇到显式模块描述符时保持未知，不能误读 Manifest。
            if archive.by_name("module-info.class").is_ok() {
                return None;
            }
            Some(automatic_module_version_from_path(&path)?)
        } else {
            None
        };
        let mut out = Vec::new();
        for (id, provider_artifact, package_name, class) in [
            (
                "javafml",
                "javafmllanguage",
                "javafmlmod",
                "FMLJavaModLanguageProvider.class",
            ),
            (
                "lowcodefml",
                "lowcodelanguage",
                "lowcodemod",
                "LowCodeModLanguageProvider.class",
            ),
        ] {
            if !matches!(artifact, "forge" | "loader") && artifact != provider_artifact {
                continue;
            }
            let package = format!("{package_root}/{package_name}/");
            if archive.by_name(&format!("{package}{class}")).is_err() {
                continue;
            }
            let version = automatic_version
                .clone()
                .or_else(|| manifest_package_implementation_version(&manifest, &package));
            if let Some(version) = version {
                out.push((id, version));
            }
        }
        Some(out)
    };
    read().unwrap_or_default()
}

fn fml_uses_module_version(bytes: &[u8]) -> Option<bool> {
    if bytes.get(..4)? != b"\xca\xfe\xba\xbe" {
        return None;
    }
    let count = u16::from_be_bytes(bytes.get(8..10)?.try_into().ok()?) as usize;
    let mut offset = 10usize;
    let mut index = 1;
    let mut constants = HashSet::new();
    // 只读已知辅助类的常量池，不加载或执行字节码。
    while index < count {
        let tag = *bytes.get(offset)?;
        offset += 1;
        let size = match tag {
            1 => {
                let length = u16::from_be_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?);
                offset += 2;
                let end = offset.checked_add(length as usize)?;
                constants.insert(std::str::from_utf8(bytes.get(offset..end)?).ok()?);
                offset = end;
                0
            }
            3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => 4,
            5 | 6 => {
                index += 1;
                8
            }
            7 | 8 | 16 | 19 | 20 => 2,
            15 => 3,
            _ => return None,
        };
        offset = offset.checked_add(size)?;
        bytes.get(..offset)?;
        index += 1;
    }
    if constants.contains("java/lang/module/ModuleDescriptor")
        && constants.contains("rawVersion")
        && constants.contains("getModule")
    {
        Some(true)
    } else if constants.contains("java/lang/Package")
        && constants.contains("getImplementationVersion")
    {
        Some(false)
    } else {
        None
    }
}

fn automatic_module_version_from_path(path: &Path) -> Option<String> {
    fn version_suffix(value: &str) -> Option<String> {
        let start = value.char_indices().find_map(|(index, ch)| {
            (ch.is_ascii_digit() && (index == 0 || value.as_bytes()[index - 1] == b'-'))
                .then_some(index)
        })?;
        let mut version = &value[start..];
        if version.ends_with(['.', '+', '-']) {
            version = &version[..version.len() - 1];
        }
        (!version.is_empty()
            && version
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'+' | b'-' | b'_')))
        .then(|| version.to_string())
    }

    let filename = path.file_name()?.to_str()?;
    // 与 SecureJarHandler 一致，优先使用实际 Maven 目录版本，重定位后才从文件名取值。
    if let Some(version_dir) = path.parent() {
        if let (Some(version), Some(artifact)) = (
            version_dir.file_name().and_then(|name| name.to_str()),
            version_dir
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str()),
        ) {
            if filename.starts_with(&format!("{artifact}-{version}")) {
                return version_suffix(version);
            }
        }
    }
    let stem = path.file_stem()?.to_str()?;
    let start = stem
        .as_bytes()
        .windows(2)
        .position(|pair| pair[0] == b'-' && pair[1].is_ascii_digit())?;
    version_suffix(&stem[start + 1..])
}

fn manifest_package_implementation_version(text: &str, package: &str) -> Option<String> {
    let normalized = text.replace("\r\n", "\n");
    let mut sections = normalized.split("\n\n");
    let main = manifest_main_attributes(sections.next().unwrap_or_default());
    // Package 的实现版本先读同名包段，缺少该属性才继承主段；其他包段不能覆盖。
    for section in sections {
        let attributes = manifest_main_attributes(section);
        if attributes.get("name").is_some_and(|name| name == package) {
            if let Some(version) = attributes.get("implementation-version") {
                return (!version.trim().is_empty()).then(|| version.trim().to_string());
            }
        }
    }
    main.get("implementation-version")
        .filter(|version| !version.trim().is_empty())
        .map(|version| version.trim().to_string())
}

#[cfg(windows)]
fn runtime_library_rules_allowed(rules: Option<&serde_json::Value>) -> bool {
    crate::installer::library_rules_value_allowed(rules)
}

#[cfg(not(windows))]
fn runtime_library_rules_allowed(rules: Option<&serde_json::Value>) -> bool {
    crate::instance::library_rules_allowed_for_current_os(rules)
}

fn collect_loader_version_from_library(
    versions: &mut HashMap<String, Vec<String>>,
    coordinate: &str,
    mc_version: &str,
    active_loader: &str,
) {
    let parts = coordinate.split(':').collect::<Vec<_>>();
    if parts.len() < 3 {
        return;
    }
    let group = parts[0];
    let artifact = parts[1];
    let raw_version = parts[2].split('@').next().unwrap_or(parts[2]);
    match (group, artifact) {
        ("net.fabricmc", "fabric-loader") if matches!(active_loader, "fabric" | "quilt") => {
            insert_loader_runtime_aliases(versions, "fabric", raw_version)
        }
        ("org.quiltmc", "quilt-loader") if active_loader == "quilt" => {
            insert_loader_runtime_aliases(versions, "quilt", raw_version)
        }
        ("net.minecraftforge", "forge") if active_loader == "forge" => {
            let version = raw_version
                .strip_prefix(&format!("{}-", mc_version))
                .or_else(|| raw_version.rsplit_once('-').map(|(_, value)| value))
                .unwrap_or(raw_version);
            insert_loader_runtime_aliases(versions, "forge", version);
        }
        ("net.neoforged", "neoforge") if active_loader == "neoforge" => {
            insert_loader_runtime_aliases(versions, "neoforge", raw_version)
        }
        ("net.neoforged", "forge" | "fmlloader")
            if active_loader == "forge" && mc_version == "1.20.1" =>
        {
            if let Some(version) = legacy_neoforge_forge_version(raw_version) {
                insert_loader_runtime_aliases(versions, "forge", version);
            }
        }
        ("cpw.mods", "modlauncher") => {
            push_identity_version(versions, "modlauncher", raw_version);
        }
        ("org.spongepowered", "mixin") => {
            push_identity_version(versions, "mixin", raw_version);
        }
        ("net.fabricmc" | "org.quiltmc", "sponge-mixin") => {
            let version = raw_version.split_once("+mixin.").map_or("", |(_, version)| version);
            push_identity_version(versions, "mixin", version);
        }
        ("io.github.llamalad7", "mixinextras-common" | "mixinextras-fabric"
            | "mixinextras-forge" | "mixinextras-neoforge") =>
        {
            push_identity_version(versions, "mixinextras", raw_version);
        }
        _ => {}
    }
}

fn legacy_neoforge_forge_version(version: &str) -> Option<&str> {
    // 安装坐标含 MC 前缀，依赖范围比较必须使用真实 Forge 47.x 版本。
    let version = version
        .trim()
        .strip_prefix("1.20.1-")
        .unwrap_or(version.trim());
    version.starts_with("47.").then_some(version)
}

fn insert_loader_runtime_aliases(
    versions: &mut HashMap<String, Vec<String>>,
    loader: &str,
    version: &str,
) {
    match normalize_loader(loader).as_str() {
        "fabric" => {
            push_identity_version(versions, "fabricloader", version);
            push_identity_version(versions, "fabric-loader", version);
        }
        "quilt" => {
            push_identity_version(versions, "quilt_loader", version);
            push_identity_version(versions, "quilt-loader", version);
        }
        "forge" => {
            for id in ["forge", "fml"] {
                push_identity_version(versions, id, version);
            }
        }
        "neoforge" => {
            // 现代 NeoForge 与 FancyModLoader 独立发版，不能把 NeoForge 版本当语言版本。
            push_identity_version(versions, "neoforge", version);
        }
        _ => {}
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PrereleasePart {
    Number(String),
    Text(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SemanticVersion {
    components: Vec<u64>,
    prerelease: Option<Vec<PrereleasePart>>,
}

fn version_matches_requirement(actual: &str, requirement: &str) -> bool {
    let actual = actual.trim();
    if requirement.trim().starts_with('{') {
        return serde_json::from_str::<serde_json::Value>(requirement)
            .is_ok_and(|value| version_matches_json_requirement(actual, &value));
    }
    if requirement.trim().starts_with('[') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(requirement) {
            // Maven 的 [1.0] 也是合法 JSON 数字数组，不能误判成 Quilt 复合条件。
            if value.as_array().is_some_and(|items| {
                items
                    .iter()
                    .all(|item| item.is_string() || item.is_object() || item.is_array())
            }) {
                return version_matches_json_requirement(actual, &value);
            }
        }
    }
    let requirement = requirement.trim().trim_matches('"');
    if requirement.is_empty() || requirement == "*" {
        return true;
    }
    if actual.is_empty() || actual.contains("${") || requirement.contains("${") {
        return false;
    }
    requirement
        .split("||")
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .any(|item| version_matches_all(actual, item))
}

fn version_matches_json_requirement(actual: &str, value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(requirement) => version_matches_requirement(actual, requirement),
        serde_json::Value::Array(items) => items
            .iter()
            .any(|item| version_matches_json_requirement(actual, item)),
        serde_json::Value::Object(map) => {
            // Quilt 的未知或畸形条件不能退化为无版本约束。
            if map.len() != 1 {
                return false;
            }
            if let Some(items) = map.get("all").and_then(serde_json::Value::as_array) {
                return items
                    .iter()
                    .all(|item| version_matches_json_requirement(actual, item));
            }
            map.get("any")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| version_matches_json_requirement(actual, item))
                })
        }
        _ => false,
    }
}

fn version_matches_all(actual: &str, requirement: &str) -> bool {
    let ranges = extract_maven_ranges(requirement);
    if !ranges.is_empty() {
        return ranges
            .iter()
            .any(|range| version_matches_maven_range(actual, range));
    }
    let parts = requirement
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() > 1 {
        return parts
            .iter()
            .all(|part| version_matches_single(actual, part));
    }
    version_matches_single(actual, requirement)
}

fn extract_maven_ranges(requirement: &str) -> Vec<String> {
    let bytes = requirement.as_bytes();
    let mut ranges = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if !matches!(bytes[index], b'[' | b'(') {
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        while index < bytes.len() && !matches!(bytes[index], b']' | b')') {
            index += 1;
        }
        if index < bytes.len() {
            ranges.push(requirement[start..=index].to_string());
            index += 1;
        }
    }
    ranges
}

fn version_matches_maven_range(actual: &str, range: &str) -> bool {
    if range.len() < 2 {
        return true;
    }
    let lower_inclusive = range.starts_with('[');
    let upper_inclusive = range.ends_with(']');
    let inner = &range[1..range.len() - 1];
    let Some((lower, upper)) = inner.split_once(',') else {
        return lower_inclusive
            && upper_inclusive
            && compare_maven_versions(actual, inner.trim()) == Some(std::cmp::Ordering::Equal);
    };
    let lower = lower.trim();
    let upper = upper.trim();
    let lower_ok = lower.is_empty()
        || compare_maven_versions(actual, lower).is_some_and(|ordering| {
            ordering == std::cmp::Ordering::Greater
                || (lower_inclusive && ordering == std::cmp::Ordering::Equal)
        });
    let upper_ok = upper.is_empty()
        || compare_maven_versions(actual, upper).is_some_and(|ordering| {
            ordering == std::cmp::Ordering::Less
                || (upper_inclusive && ordering == std::cmp::Ordering::Equal)
        });
    lower_ok && upper_ok
}

enum MavenVersionPart {
    Number(String),
    Qualifier(String),
    List(usize),
}

struct MavenVersion {
    lists: Vec<Vec<MavenVersionPart>>,
}

impl MavenVersion {
    fn descend(&mut self, current: usize) -> usize {
        let child = self.lists.len();
        self.lists[current].push(MavenVersionPart::List(child));
        self.lists.push(Vec::new());
        child
    }

    fn push_part(&mut self, current: usize, value: &str, numeric: bool) {
        let part = if numeric || value.is_empty() {
            // 数字段按有效位数比较，不受整数溢出或三段 SemVer 限制。
            MavenVersionPart::Number(value.trim_start_matches('0').to_string())
        } else {
            MavenVersionPart::Qualifier(normalize_maven_qualifier(value, false).to_string())
        };
        self.lists[current].push(part);
    }

    fn normalize(&mut self) {
        for list_index in (0..self.lists.len()).rev() {
            for part_index in (0..self.lists[list_index].len()).rev() {
                let part = &self.lists[list_index][part_index];
                let is_null = match part {
                    MavenVersionPart::Number(value) | MavenVersionPart::Qualifier(value) => {
                        value.is_empty()
                    }
                    MavenVersionPart::List(child) => self.lists[*child].is_empty(),
                };
                if is_null {
                    self.lists[list_index].remove(part_index);
                } else if !matches!(part, MavenVersionPart::List(_)) {
                    break;
                }
            }
        }
    }
}

fn normalize_maven_qualifier(value: &str, followed_by_digit: bool) -> &str {
    match value {
        "ga" | "final" | "release" => "",
        "cr" => "rc",
        "a" if followed_by_digit => "alpha",
        "b" if followed_by_digit => "beta",
        "m" if followed_by_digit => "milestone",
        _ => value,
    }
}

fn maven_qualifier_key(value: &str) -> (u8, &str) {
    let rank = match value {
        "alpha" => 0,
        "beta" => 1,
        "milestone" => 2,
        "rc" => 3,
        "snapshot" => 4,
        "" => 5,
        "sp" => 6,
        _ => 7,
    };
    (rank, if rank == 7 { value } else { "" })
}

fn parse_maven_version(value: &str) -> Option<MavenVersion> {
    let value = value.trim().to_lowercase();
    if value.is_empty() {
        return None;
    }
    let mut version = MavenVersion {
        lists: vec![Vec::new()],
    };
    let mut current = 0;
    let mut start = 0;
    let mut numeric = false;
    // Maven 的连字符和数字/文本切换形成子列表，不能套用 SemVer 预发布规则。
    for (index, ch) in value.char_indices() {
        if matches!(ch, '.' | '-') {
            version.push_part(current, &value[start..index], numeric);
            start = index + 1;
            if ch == '-' {
                current = version.descend(current);
            }
        } else if ch.is_ascii_digit() {
            if !numeric && index > start {
                if !version.lists[current].is_empty() {
                    current = version.descend(current);
                }
                version.lists[current].push(MavenVersionPart::Qualifier(
                    normalize_maven_qualifier(&value[start..index], true).to_string(),
                ));
                start = index;
                current = version.descend(current);
            }
            numeric = true;
        } else {
            if numeric && index > start {
                version.push_part(current, &value[start..index], true);
                start = index;
                current = version.descend(current);
            }
            numeric = false;
        }
    }
    if start < value.len() {
        if !numeric && !version.lists[current].is_empty() {
            current = version.descend(current);
        }
        version.push_part(current, &value[start..], numeric);
    }
    version.normalize();
    Some(version)
}

fn compare_maven_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering::{Equal, Greater, Less};
    use MavenVersionPart::{List, Number, Qualifier};

    let left = parse_maven_version(left)?;
    let right = parse_maven_version(right)?;
    let left_root = List(0);
    let right_root = List(0);
    // 用显式栈避免畸形版本号触发深递归。
    let mut pending = vec![(Some(&left_root), Some(&right_root))];
    while let Some((a, b)) = pending.pop() {
        let ordering = match (a, b) {
            (Some(List(_)), Some(List(_))) | (Some(List(_)), None) | (None, Some(List(_))) => {
                let a_list = match a {
                    Some(List(index)) => left.lists[*index].as_slice(),
                    _ => &[],
                };
                let b_list = match b {
                    Some(List(index)) => right.lists[*index].as_slice(),
                    _ => &[],
                };
                for index in (0..a_list.len().max(b_list.len())).rev() {
                    pending.push((a_list.get(index), b_list.get(index)));
                }
                Equal
            }
            (Some(Number(a)), Some(Number(b))) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (Some(Qualifier(a)), Some(Qualifier(b))) => {
                maven_qualifier_key(a).cmp(&maven_qualifier_key(b))
            }
            (Some(Number(a)), None) => (!a.is_empty()).cmp(&false),
            (None, Some(Number(b))) => false.cmp(&!b.is_empty()),
            (Some(Qualifier(a)), None) => maven_qualifier_key(a).cmp(&maven_qualifier_key("")),
            (None, Some(Qualifier(b))) => maven_qualifier_key("").cmp(&maven_qualifier_key(b)),
            (Some(Number(_)), _) | (Some(List(_)), Some(Qualifier(_))) => Greater,
            (_, Some(Number(_))) | (Some(Qualifier(_)), Some(List(_))) => Less,
            (None, None) => Equal,
        };
        if ordering != Equal {
            return Some(ordering);
        }
    }
    Some(Equal)
}

fn version_matches_single(actual: &str, requirement: &str) -> bool {
    let requirement = requirement.trim();
    if requirement.is_empty() || requirement == "*" {
        return true;
    }
    if requirement
        .split(['+', '-'])
        .next()
        .unwrap_or(requirement)
        .split('.')
        .any(|part| part == "*" || part.eq_ignore_ascii_case("x"))
    {
        return version_matches_wildcard(actual, requirement);
    }
    // Fabric 的非语义版本含闭区间边界时只按字符串相等匹配，不能推断大小。
    if let Some(expected) = requirement.strip_prefix(">=") {
        return compare_semantic_versions(actual, expected.trim())
            .map(|ordering| {
                matches!(
                    ordering,
                    std::cmp::Ordering::Greater | std::cmp::Ordering::Equal
                )
            })
            .unwrap_or_else(|| actual.trim() == expected.trim());
    }
    if let Some(expected) = requirement.strip_prefix("<=") {
        return compare_semantic_versions(actual, expected.trim())
            .map(|ordering| {
                matches!(
                    ordering,
                    std::cmp::Ordering::Less | std::cmp::Ordering::Equal
                )
            })
            .unwrap_or_else(|| actual.trim() == expected.trim());
    }
    if let Some(expected) = requirement.strip_prefix('>') {
        return compare_semantic_versions(actual, expected.trim())
            == Some(std::cmp::Ordering::Greater);
    }
    if let Some(expected) = requirement.strip_prefix('<') {
        return compare_semantic_versions(actual, expected.trim())
            == Some(std::cmp::Ordering::Less);
    }
    if let Some(expected) = requirement.strip_prefix('=') {
        return versions_equal(actual, expected.trim());
    }
    if let Some(expected) = requirement.strip_prefix('^') {
        return version_matches_caret(actual, expected.trim());
    }
    if let Some(expected) = requirement.strip_prefix('~') {
        return version_matches_tilde(actual, expected.trim());
    }
    versions_equal(actual, requirement)
}

fn version_matches_caret(actual: &str, expected: &str) -> bool {
    let (Some(actual), Some(expected)) = (
        parse_semantic_version(actual),
        parse_semantic_version(expected),
    ) else {
        return actual.trim() == expected.trim();
    };
    if compare_semantic_values(&actual, &expected) == std::cmp::Ordering::Less {
        return false;
    }

    // Fabric 的 ^ 始终限制同一 major，0.x 也没有 npm 式的特殊收紧。
    actual.components[0] == expected.components[0]
}

fn version_matches_tilde(actual: &str, expected: &str) -> bool {
    let (Some(actual), Some(expected)) = (
        parse_semantic_version(actual),
        parse_semantic_version(expected),
    ) else {
        return actual.trim() == expected.trim();
    };
    if compare_semantic_values(&actual, &expected) == std::cmp::Ordering::Less {
        return false;
    }
    // 缺少 minor 时补零；直接比较核心分量，排除下一 minor 的所有预发布版本。
    actual.components[0] == expected.components[0]
        && actual.components.get(1).copied().unwrap_or(0)
            == expected.components.get(1).copied().unwrap_or(0)
}

#[cfg(test)]
fn compare_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    compare_semantic_versions(left, right)
}

fn versions_equal(left: &str, right: &str) -> bool {
    compare_semantic_versions(left, right)
        .map(|ordering| ordering == std::cmp::Ordering::Equal)
        .unwrap_or_else(|| left.trim() == right.trim())
}

fn version_matches_wildcard(actual: &str, requirement: &str) -> bool {
    let Some(actual) = parse_semantic_version(actual) else {
        return false;
    };
    let requirement = requirement.trim_start_matches('=').trim();
    if requirement.contains(['-', '+']) {
        return false;
    }
    let mut found_wildcard = false;
    for (index, part) in requirement.split('.').enumerate() {
        if part == "*" || part.eq_ignore_ascii_case("x") {
            if index == 0 {
                return requirement == "*";
            }
            found_wildcard = true;
            continue;
        }
        if found_wildcard || part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
            return false;
        }
        let Ok(expected) = part.parse::<u64>() else {
            return false;
        };
        if actual.components.get(index).copied().unwrap_or(0) != expected {
            return false;
        }
    }
    found_wildcard
}

fn compare_semantic_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    let left = parse_semantic_version(left)?;
    let right = parse_semantic_version(right)?;
    Some(compare_semantic_values(&left, &right))
}

fn compare_semantic_values(left: &SemanticVersion, right: &SemanticVersion) -> std::cmp::Ordering {
    let core_ordering = compare_semantic_components(&left.components, &right.components);
    if core_ordering != std::cmp::Ordering::Equal {
        return core_ordering;
    }

    match (&left.prerelease, &right.prerelease) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(left), Some(right)) => {
            for index in 0..left.len().max(right.len()) {
                let ordering = match (left.get(index), right.get(index)) {
                    (Some(PrereleasePart::Number(a)), Some(PrereleasePart::Number(b))) => {
                        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
                    }
                    (Some(PrereleasePart::Text(a)), Some(PrereleasePart::Text(b))) => a.cmp(b),
                    (Some(PrereleasePart::Number(_)), Some(PrereleasePart::Text(_))) => {
                        std::cmp::Ordering::Less
                    }
                    (Some(PrereleasePart::Text(_)), Some(PrereleasePart::Number(_))) => {
                        std::cmp::Ordering::Greater
                    }
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (Some(_), None) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                };
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
            std::cmp::Ordering::Equal
        }
    }
}

fn compare_semantic_components(left: &[u64], right: &[u64]) -> std::cmp::Ordering {
    let component_count = left.len().max(right.len());
    for index in 0..component_count {
        let ordering = left
            .get(index)
            .copied()
            .unwrap_or(0)
            .cmp(&right.get(index).copied().unwrap_or(0));
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    std::cmp::Ordering::Equal
}

fn parse_semantic_version(value: &str) -> Option<SemanticVersion> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let precedence = value
        .split_once('+')
        .map_or(value, |(precedence, _)| precedence);
    let (core, prerelease) = precedence
        .split_once('-')
        .map_or((precedence, None), |(core, prerelease)| {
            (core, Some(prerelease))
        });
    let components = core
        .split('.')
        .map(|part| {
            if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
                return None;
            }
            part.parse::<u64>().ok()
        })
        .collect::<Option<Vec<_>>>()?;
    if components.is_empty() {
        return None;
    }
    let prerelease = match prerelease {
        Some("") => Some(Vec::new()),
        Some(prerelease) => Some(
            prerelease
                .split('.')
                .map(|part| {
                    if part.is_empty() || !valid_semantic_identifier(part) {
                        return None;
                    }
                    if part.chars().all(|ch| ch.is_ascii_digit())
                        && (part == "0" || !part.starts_with('0'))
                    {
                        Some(PrereleasePart::Number(part.to_string()))
                    } else {
                        Some(PrereleasePart::Text(part.to_string()))
                    }
                })
                .collect::<Option<Vec<_>>>()?,
        ),
        None => None,
    };
    Some(SemanticVersion {
        components,
        prerelease,
    })
}

fn valid_semantic_identifier(value: &str) -> bool {
    value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
}

fn dependency_is_satisfied(
    mod_id: &str,
    version_req: &str,
    installed: &HashMap<String, Vec<String>>,
    runtime_versions: &HashMap<String, Vec<String>>,
) -> bool {
    if let Some(versions) = runtime_versions.get(mod_id) {
        return versions.is_empty() || versions_satisfy_requirement(versions, version_req);
    }
    installed
        .get(mod_id)
        .is_some_and(|versions| versions_satisfy_requirement(versions, version_req))
}

fn versions_satisfy_requirement(versions: &[String], requirement: &str) -> bool {
    let requirement = requirement.trim();
    if requirement.is_empty() || requirement == "*" {
        return true;
    }
    if versions.is_empty() {
        // 提供者存在不等于满足指定版本；只有无版本要求时才允许未知版本。
        return false;
    }
    versions
        .iter()
        .any(|version| version_matches_requirement(version, requirement))
}

fn load_meta_cache(game_root: &Path, instance_name: &str) -> ModMetaCache {
    let path = meta_cache_path(game_root, instance_name);
    if ensure_managed_path_safe(&path).is_err() {
        return ModMetaCache::default();
    }
    let data = match std::fs::read_to_string(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Ok(Some(legacy_path)) = crate::mod_update::exact_legacy_instance_sidecar_path(
                game_root,
                instance_name,
                &path,
            ) else {
                return ModMetaCache::default();
            };
            let Ok(data) = std::fs::read_to_string(legacy_path) else {
                return ModMetaCache::default();
            };
            data
        }
        Err(_) => return ModMetaCache::default(),
    };
    let cache: ModMetaCache = serde_json::from_str(&data).unwrap_or_default();
    if cache.version != META_CACHE_VERSION {
        return ModMetaCache::default();
    }
    cache
}

fn save_meta_cache(
    game_root: &Path,
    instance_name: &str,
    cache: &ModMetaCache,
) -> Result<(), String> {
    let _file_task = crate::instance::begin_file_task()?;
    let path = meta_cache_path(game_root, instance_name);
    // 建目录前也检查完整路径，避免目录联接把缓存创建到游戏目录外。
    ensure_managed_path_safe(&path)?;
    let dir = path
        .parent()
        .ok_or_else(|| "Mod 元数据缓存路径无效".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    ensure_managed_path_safe(&path)?;
    let data = serde_json::to_vec_pretty(cache).map_err(|e| e.to_string())?;
    let temp_path = dir.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().unwrap().to_string_lossy(),
        std::process::id(),
        META_CACHE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    ensure_managed_path_safe(&temp_path)?;
    // 只有成功独占创建的临时文件才归本次操作所有，失败时不清理已有文件。
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|e| format!("创建 Mod 元数据缓存临时文件失败: {}", e))?;
    let write_result = (|| -> Result<(), String> {
        file.write_all(&data)
            .map_err(|e| format!("写入 Mod 元数据缓存失败: {}", e))?;
        file.sync_all()
            .map_err(|e| format!("同步 Mod 元数据缓存失败: {}", e))?;
        Ok(())
    })();
    drop(file);
    let result = write_result.and_then(|_| atomic_replace_meta_cache(&temp_path, &path));
    if result.is_err() && ensure_managed_path_safe(&temp_path).is_ok() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

#[cfg(windows)]
fn atomic_replace_meta_cache(temp_path: &Path, target_path: &Path) -> Result<(), String> {
    ensure_managed_path_safe(temp_path)?;
    ensure_managed_path_safe(target_path)?;
    #[link(name = "Kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, target: *const u16, flags: u32) -> i32;
    }
    let source = crate::windows_paths::extended_path_wide(temp_path)
        .map_err(|e| format!("解析 Mod 缓存临时文件路径失败: {}", e))?;
    let target = crate::windows_paths::extended_path_wide(target_path)
        .map_err(|e| format!("解析 Mod 缓存文件路径失败: {}", e))?;
    // 同目录一次替换保留旧缓存，避免先删除目标后中断导致缓存丢失。
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let replaced = unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if replaced == 0 {
        Err(format!(
            "原子替换 Mod 元数据缓存失败: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_replace_meta_cache(temp_path: &Path, target_path: &Path) -> Result<(), String> {
    ensure_managed_path_safe(temp_path)?;
    ensure_managed_path_safe(target_path)?;
    std::fs::rename(temp_path, target_path)
        .map_err(|e| format!("原子替换 Mod 元数据缓存失败: {}", e))
}

fn meta_cache_path(game_root: &Path, instance_name: &str) -> PathBuf {
    game_root
        .join(META_CACHE_DIR)
        .join(META_CACHE_SUBDIR)
        .join(format!(
            "{}.json",
            crate::instance::instance_storage_key(game_root, instance_name)
        ))
}

fn normalize_mod_id(value: &str) -> String {
    let value = value.trim();
    match value.split_once(':') {
        // Quilt 的 Maven group 区分大小写，Mod ID 的既有归一化规则保持不变。
        Some((group, id)) => format!("{}:{}", group, id.to_ascii_lowercase()),
        None => value.to_ascii_lowercase(),
    }
}

fn normalize_rel_path(value: &str) -> String {
    value.replace('\\', "/")
}

fn json_dependency_value_to_string(value: &serde_json::Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    if let Some(items) = value.as_array() {
        if items.iter().any(|item| !item.is_string()) {
            return value.to_string();
        }
        return items
            .iter()
            .filter_map(|item| item.as_str().map(|text| text.to_string()))
            .collect::<Vec<_>>()
            .join(" || ");
    }
    if value.is_object() {
        return value.to_string();
    }
    String::new()
}

fn toml_value_to_string(value: &toml::Value) -> String {
    value
        .as_str()
        .map(|text| text.to_string())
        .unwrap_or_else(|| value.to_string().trim_matches('"').to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn quilt裸版本使用兼容范围而fabric保持等值() {
        let quilt = super::parse_quilt_value(
            "main.jar",
            &serde_json::json!({"quilt_loader": {
                "id":"main", "version":"1", "depends":[{"id":"api", "versions":{"all":["2.0.0", "<2.5.0"]}}]
            }}),
        );
        for (version, accepted) in [
            ("2.0.0", true),
            ("2.4.0", true),
            ("2.5.0", false),
            ("3.0.0", false),
        ] {
            let runtime = HashMap::from([("api".to_string(), vec![version.to_string()])]);
            assert_eq!(
                detect_missing_dependencies(&quilt, &runtime).is_empty(),
                accepted
            );
        }
        let fabric = super::parse_fabric_value(
            "main.jar",
            &serde_json::json!({"schemaVersion":1, "id":"main", "version":"1", "depends":{"api":"2.0.0"}}),
        );
        assert!(!detect_missing_dependencies(
            &fabric,
            &HashMap::from([("api".to_string(), vec!["2.4.0".to_string()])])
        )
        .is_empty());
    }

    #[test]
    fn quilt命名空间区分主身份和带版本的提供身份() {
        let consumer = super::parse_quilt_value(
            "consumer.jar",
            &serde_json::json!({"quilt_loader": {
                "id":"consumer", "version":"1", "depends":[{"id":"org.Example:api", "versions":"2.0.0"}, {"id":"other:alias", "versions":"3.0.0"}]
            }}),
        );
        let provider = super::parse_quilt_value(
            "api.jar",
            &serde_json::json!({"quilt_loader": {
                "group":"org.Example", "id":"api", "version":"2.4.0", "provides":[{"id":"other:alias", "version":"3.2.0"}]
            }}),
        );
        let mut mods = consumer.clone();
        mods.extend(provider.clone());
        assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
        assert_eq!(provider[0].mod_id, "api");
        assert_eq!(provider[0].provides, vec!["alias"]);
        mods[1].rules.group = "org.example".to_string();
        assert_eq!(
            detect_missing_dependencies(&mods, &HashMap::new())[0].dependency_id,
            "org.Example:api"
        );
        mods[1].rules.group = "org.Example".to_string();
        mods[1]
            .provided_versions
            .insert("other:alias".to_string(), vec!["4.0.0".to_string()]);
        assert_eq!(
            detect_missing_dependencies(&mods, &HashMap::new())[0].dependency_id,
            "other:alias"
        );
    }

    #[test]
    fn quilt和forge可选依赖缺席允许但已安装版本必须兼容() {
        let quilt = super::parse_quilt_value(
            "main.jar",
            &serde_json::json!({"quilt_loader": {
                "id":"main", "version":"1", "depends":[{"id":"api", "versions":">=2", "optional":true}]
            }}),
        );
        let forge = super::parse_forge_mods_toml("main.jar", "[[mods]]\nmodId='main'\nversion='1'\n[[dependencies.main]]\nmodId='api'\nmandatory=false\nversionRange='[2,)'", "forge").unwrap();
        for mods in [quilt, forge] {
            assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
            for (version, accepted) in [("1", false), ("2", true)] {
                let mut with_api = mods.clone();
                let mut api = descriptor_fixture("api.jar", &mods[0].loader, "api", "");
                api.version = version.to_string();
                with_api.push(api);
                assert_eq!(
                    detect_missing_dependencies(&with_api, &HashMap::new()).is_empty(),
                    accepted
                );
            }
        }
    }

    #[test]
    fn fabric仅软化旧schema中匹配环境禁用目标且没有可用候选的依赖() {
        for (schema, disabled_version, loader, expected_missing) in [
            (0, "2", "fabric", false),
            (1, "2", "fabric", false),
            (2, "2", "fabric", true),
            (1, "1", "fabric", true),
            (1, "2", "quilt", true),
        ] {
            let mut mods = super::parse_fabric_value(
                "main.jar",
                &if schema == 0 {
                    serde_json::json!({"schemaVersion":0, "id":"main", "version":"1", "requires":{"api":">=2"}})
                } else {
                    serde_json::json!({"schemaVersion":schema, "id":"main", "version":"1", "depends":{"api":">=2"}})
                },
            );
            mods.extend(super::parse_fabric_value("server.jar", &serde_json::json!({"schemaVersion":1, "id":"api", "version":disabled_version, "environment":"server"})));
            let active = select_active_metadata(&mods, loader);
            assert_eq!(
                !detect_missing_dependencies(&active, &HashMap::new()).is_empty(),
                expected_missing,
                "schema={schema}, loader={loader}"
            );
            mods.extend(super::parse_fabric_value(
                "client.jar",
                &serde_json::json!({"schemaVersion":1, "id":"api", "version":"1", "environment":"client"}),
            ));
            assert!(!detect_missing_dependencies(
                &select_active_metadata(&mods, loader),
                &HashMap::new()
            )
            .is_empty());
        }
    }

    #[test]
    fn fabric内嵌服务端候选也可以软化旧schema的环境依赖() {
        let server = metadata_zip(&[(
            "fabric.mod.json",
            br#"{"schemaVersion":1, "id":"api","version":"2","environment":"server"}"#,
        )]);
        let bytes = dependency_jar(
            "fabric",
            "main",
            "1",
            &[("api", ">=2")],
            &[("META-INF/jars/api.jar", server)],
        );
        let mods = parse_fixture_jar(bytes, "main.jar", "fabric");
        assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
        assert!(!collect_provided_mod_versions(&mods).contains_key("api"));
    }

    #[test]
    fn fabric硬冲突按版本检查并阻止新增事务() {
        let main = super::parse_fabric_value(
            "main.jar",
            &serde_json::json!({"schemaVersion":1, "id":"main", "version":"1", "breaks":{"other":"<2"}}),
        );
        for (version, accepted) in [("1", false), ("2", true)] {
            let mut after = main.clone();
            after.extend(super::parse_fabric_value(
                "other.jar",
                &serde_json::json!({"id":"other", "version":version}),
            ));
            assert_eq!(
                super::validate_dependency_difference(
                    &main,
                    &after,
                    &HashMap::new(),
                    |_, _| None
                )
                .is_ok(),
                accepted
            );
        }
        assert!(detect_missing_dependencies(&main, &HashMap::new()).is_empty());
    }

    #[test]
    fn quilt硬冲突组合是且关系且unless可以解除冲突() {
        let main = super::parse_quilt_value(
            "main.jar",
            &serde_json::json!({"quilt_loader": {
                "id":"main", "version":"1", "breaks":[["api_a", {"id":"api_b", "versions":"1.0.0", "unless":["compat_a", "compat_b"]}]]
            }}),
        );
        let mut runtime = HashMap::from([("api_a".to_string(), vec!["1".to_string()])]);
        assert!(detect_missing_dependencies(&main, &runtime).is_empty());
        runtime.insert("api_b".to_string(), vec!["1.5.0".to_string()]);
        assert_eq!(detect_missing_dependencies(&main, &runtime).len(), 1);
        runtime.insert("compat_b".to_string(), vec!["1".to_string()]);
        assert!(detect_missing_dependencies(&main, &runtime).is_empty());
    }

    #[test]
    fn quilt硬冲突的unless可以选择内嵌兼容包解除() {
        let mut main = super::parse_quilt_value(
            "main.jar",
            &serde_json::json!({"quilt_loader": {
                "id":"main", "version":"1", "breaks":[{"id":"api", "unless":"compat"}]
            }}),
        );
        let runtime = HashMap::from([("api".to_string(), vec!["1".to_string()])]);
        assert_eq!(detect_missing_dependencies(&main, &runtime).len(), 1);
        main[0].embedded_mods = super::parse_quilt_value(
            "main.jar",
            &serde_json::json!({"quilt_loader": {
                "id":"compat", "version":"1", "depends":["compat_dependency"]
            }}),
        );
        assert_eq!(
            detect_missing_dependencies(&main, &runtime)[0].dependency_id,
            "compat_dependency"
        );
        main[0].embedded_mods[0].dependencies.clear();
        assert!(detect_missing_dependencies(&main, &runtime).is_empty());
    }

    #[test]
    fn 不同主身份共同提供第三身份会阻止提交但不按别名替换() {
        for loader in ["fabric", "quilt"] {
            let mut first = descriptor_fixture("first.jar", loader, "first", "");
            first.provides = vec!["shared".to_string()];
            let mut second = descriptor_fixture("second.jar", loader, "second", "");
            second.provides = vec!["shared".to_string()];
            let before = vec![first];
            let after = vec![before[0].clone(), second];
            let error = super::validate_dependency_difference(
                &before,
                &after,
                &HashMap::new(),
                |_, _| None,
            )
            .unwrap_err();
            assert!(error.contains("shared"));
            assert_eq!(after[0].mod_id, "first");
            assert_eq!(after[1].mod_id, "second");
        }
    }

    #[test]
    fn 更新新增重复主身份被拒绝且不重复阻止已有冲突() {
        let first = descriptor_fixture("first.jar", "forge", "first", "");
        let second = descriptor_fixture("second.jar", "forge", "second", "");
        let before = vec![first, second.clone()];
        let mut after = before.clone();
        let mut extra = second;
        extra.file = "first-new.jar".to_string();
        after.push(extra);
        assert!(super::validate_dependency_difference(
            &before,
            &after,
            &HashMap::new(),
            |_, _| None
        )
        .unwrap_err()
        .contains("second"));
        assert!(super::validate_dependency_difference(
            &after,
            &after,
            &HashMap::new(),
            |_, _| None
        )
        .is_ok());
    }

    #[test]
    fn quilt必须加载的内嵌候选不能遗漏依赖但同id可以回退版本() {
        let required = metadata_zip(&[("quilt.mod.json", br#"{"quilt_loader":{"id":"inner","version":"2","load_type":"always","depends":["missing_api"]}}"#)]);
        let bytes = dependency_jar(
            "quilt",
            "main",
            "1",
            &[],
            &[("META-INF/jars/inner.jar", required)],
        );
        let mut mods = parse_fixture_jar(bytes, "main.jar", "quilt");
        assert_eq!(
            detect_missing_dependencies(&mods, &HashMap::new())[0].dependency_id,
            "missing_api"
        );
        assert!(super::validate_dependency_difference(
            &[],
            &mods,
            &HashMap::new(),
            |_, _| None
        )
        .is_err());
        mods[0].embedded_mods.extend(super::parse_quilt_value("main.jar", &serde_json::json!({"quilt_loader":{"id":"inner","version":"1","load_type":"if_required"}})));
        assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
        mods[0].embedded_mods.pop();
        mods[0].embedded_mods[0].rules.load_type = "if_required".to_string();
        assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
    }

    #[test]
    fn jarjar普通java库的坐标范围冲突也会阻止提交() {
        for loader in ["forge", "neoforge"] {
            let library = metadata_zip(&[("example/Library.class", b"fixture")]);
            let first = jarjar_fixture(
                loader,
                "first",
                &[("shared", "1.5", "[1,2)", library.clone())],
            );
            let second = jarjar_fixture(
                loader,
                "second",
                &[("shared", "2.5", "[2,3)", library.clone())],
            );
            let before = parse_fixture_jar(first, "first.jar", loader);
            let mut after = before.clone();
            after.extend(parse_fixture_jar(second, "second.jar", loader));
            assert!(!collect_provided_mod_versions(&after).contains_key("fixture:shared"));
            assert!(super::validate_dependency_difference(
                &before,
                &after,
                &HashMap::new(),
                |_, _| None
            )
            .unwrap_err()
            .contains("JarJar fixture:shared"));
            for item in &mut after {
                item.embedded_mods[0].jarjar.as_mut().unwrap().version_req = "[1,3)".to_string();
            }
            assert!(detect_missing_dependencies(&after, &HashMap::new()).is_empty());
        }
    }

    #[test]
    fn 未声明jarjar的目录文件不能满足forge依赖() {
        for loader in ["forge", "neoforge"] {
            let inner = dependency_jar(loader, "inner", "1", &[], &[]);
            let outer = dependency_jar(
                loader,
                "main",
                "1",
                &[("inner", "*")],
                &[("META-INF/jars/inner.jar", inner.clone())],
            );
            let mods = parse_fixture_jar(outer, "main.jar", loader);
            assert_eq!(
                detect_missing_dependencies(&mods, &HashMap::new())[0].dependency_id,
                "inner"
            );
            let declared = jarjar_fixture(loader, "main", &[("inner", "1", "[1,)", inner)]);
            let mut mods = parse_fixture_jar(declared, "main.jar", loader);
            mods[0].dependencies = vec![super::DependencyRequirement {
                mod_id: "inner".to_string(),
                version_req: "*".to_string(),
                required: true,
                alternatives: None,
                unless: None,
            }];
            assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
        }
    }

    #[test]
    fn quilt可以独立选择fabric叶子而原生fabric保留父来源约束() {
        let leaf = dependency_jar("fabric", "leaf_api", "1", &[], &[]);
        let parent = dependency_jar(
            "fabric",
            "parent",
            "1",
            &[("missing_parent_api", "*")],
            &[("META-INF/jars/leaf.jar", leaf)],
        );
        for loader in ["quilt", "fabric"] {
            let main = dependency_jar(
                loader,
                "main",
                "1",
                &[("leaf_api", "*")],
                &[("META-INF/jars/parent.jar", parent.clone())],
            );
            let mods = parse_fixture_jar(main, "main.jar", loader);
            assert_eq!(
                detect_missing_dependencies(&mods, &HashMap::new()).is_empty(),
                loader == "quilt"
            );
            if loader == "quilt" {
                let mut with_parent = mods;
                with_parent[0]
                    .dependencies
                    .push(super::DependencyRequirement {
                        mod_id: "parent".to_string(),
                        version_req: "*".to_string(),
                        required: true,
                        alternatives: None,
                        unless: None,
                    });
                assert_eq!(
                    detect_missing_dependencies(&with_parent, &HashMap::new())[0].dependency_id,
                    "missing_parent_api"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn 中文长路径的元数据缓存可以新建并替换() {
        let directory = crate::windows_paths::test_support::LongPathDirectory::new("mod-meta");
        let target = super::meta_cache_path(&directory.path, "中文实例");
        for name in ["旧模组.jar", "新模组.jar"] {
            let cache = meta_cache_fixture(name);
            super::save_meta_cache(&directory.path, "中文实例", &cache).unwrap();
            let actual: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
            let files = actual["files"].as_object().unwrap();
            assert_eq!(files.len(), 1);
            assert!(files.contains_key(name));
            assert_eq!(
                std::fs::read_dir(target.parent().unwrap()).unwrap().count(),
                1
            );
        }
    }

    use super::{
        collect_embedded_provided_mod_versions, collect_provided_mod_versions,
        compare_maven_versions, compare_versions, dependency_is_satisfied,
        detect_loader_mismatches, detect_missing_dependencies, forge_descriptor_loader,
        loader_is_compatible, parse_forge_mods_toml,
        parse_mcmod_info, parse_quilt_value, select_active_metadata, version_matches_requirement,
        DependencyRequirement, ModArchiveBudget, ModMetadata,
    };
    use std::collections::HashMap;
    use std::io::{Cursor, Read, Write};

    fn dependency_fixture_dir() -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "oaoi-active-mods-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn meta_cache_fixture(file_name: &str) -> super::ModMetaCache {
        let mut cache = super::ModMetaCache::default();
        cache.files.insert(
            file_name.to_string(),
            super::CachedModFile {
                path: file_name.to_string(),
                size: 1,
                modified_time: 1,
                content_sha1: String::new(),
                loader: "fabric".to_string(),
                mods: Vec::new(),
                archive_usage: super::ModArchiveUsage::default(),
                parse_error: None,
            },
        );
        cache
    }

    #[test]
    fn 诊断缓存按相同额度累计可解析与异常归档() {
        let fixture = UpdateDependencyFixture::new();
        let mut cache = super::ModMetaCache::default();
        let paths = [
            (
                "a.jar",
                fixture.installed("a.jar", r#"{"schemaVersion":1,"id":"valid","version":"1"}"#),
            ),
            ("b.jar", fixture.installed("b.jar", "{")),
            (
                "c.jar",
                fixture.installed("c.jar", r#"{"schemaVersion":1,"id":"last","version":"1"}"#),
            ),
        ];
        let mut diagnostics = Vec::new();
        for _ in 0..2 {
            let mut changed = false;
            let mut budget = ModArchiveBudget::new(2, 1024, 8);
            let errors = paths
                .iter()
                .map(|(name, path)| {
                    super::read_mod_metadata_with_cache(
                        path,
                        &format!("mods/{name}"),
                        "fabric",
                        &mut cache,
                        &mut changed,
                        &mut budget,
                    )
                    .err()
                })
                .collect::<Vec<_>>();
            assert!(errors[0].is_none());
            assert!(errors[1].is_some());
            assert!(errors[2].as_deref().unwrap().contains("累计压缩条目"));
            diagnostics.push((errors, changed));
        }
        assert_eq!(diagnostics[0].0, diagnostics[1].0);
        assert!(diagnostics[0].1);
        assert!(!diagnostics[1].1);
    }

    #[test]
    fn 依赖诊断先恢复尚未提交的在线文件() {
        let fixture = UpdateDependencyFixture::new();
        let game_root = fixture.root.join(".minecraft");
        let mods_dir = game_root.join("versions/test/mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let inst_dir = mods_dir.parent().unwrap();
        std::fs::write(
            inst_dir.join("test.json"),
            br#"{"id":"test","clientVersion":"1.20.1","loaderType":"fabric"}"#,
        ).unwrap();
        let identity = crate::mod_update::instance_directory_token(inst_dir).unwrap().unwrap();
        let installed = mods_dir.join("installed.jar");
        let stage = fixture.root.join("pending.jar");
        let target = mods_dir.join("pending.jar");
        write_descriptor_jar(
            &installed,
            &[(
                "fabric.mod.json",
                r#"{"schemaVersion":1,"id":"valid","version":"1"}"#,
            )],
        );
        std::fs::copy(&installed, &stage).unwrap();
        let transaction =
            crate::mod_update::begin_online_mod_transaction(&game_root, "test").unwrap();
        let sha1 = crate::downloader::fs::hash_file_sha1(&stage).unwrap();
        crate::mod_update::prepare_online_file_creation(
            &game_root,
            "test",
            &transaction,
            &target,
            &sha1,
        )
        .unwrap();
        std::fs::rename(stage, &target).unwrap();

        let result = super::analyze_instance_mods_blocking(
            &game_root.to_string_lossy(),
            "test",
            &identity,
            None,
        )
        .unwrap();
        assert_eq!(result.scanned_files, 1);
        assert!(result.duplicates.is_empty());
        assert!(!target.exists());
    }

    #[test]
    fn meta_cache_正常替换保留完整新缓存且不遗留临时文件() {
        let fixture = UpdateDependencyFixture::new();
        super::save_meta_cache(&fixture.root, "test", &meta_cache_fixture("old.jar")).unwrap();
        super::save_meta_cache(&fixture.root, "test", &meta_cache_fixture("new.jar")).unwrap();
        let cache = super::load_meta_cache(&fixture.root, "test");
        assert!(cache.files.contains_key("new.jar"));
        assert!(!cache.files.contains_key("old.jar"));
        let path = super::meta_cache_path(&fixture.root, "test");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(windows)]
    #[test]
    fn meta_cache_windows替换受文件锁阻止时保留旧缓存并清理临时文件() {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = UpdateDependencyFixture::new();
        super::save_meta_cache(&fixture.root, "test", &meta_cache_fixture("old.jar")).unwrap();
        let path = super::meta_cache_path(&fixture.root, "test");
        let original = std::fs::read(&path).unwrap();
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        assert!(
            super::save_meta_cache(&fixture.root, "test", &meta_cache_fixture("new.jar")).is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(super::load_meta_cache(&fixture.root, "test")
            .files
            .contains_key("old.jar"));
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        drop(locked);
        super::save_meta_cache(&fixture.root, "test", &meta_cache_fixture("new.jar")).unwrap();
        assert!(super::load_meta_cache(&fixture.root, "test")
            .files
            .contains_key("new.jar"));
    }

    #[cfg(windows)]
    fn create_meta_cache_test_junction(link: &std::path::Path, target: &std::path::Path) {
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
    #[test]
    fn meta_cache_windows目录联接拒绝读取和覆盖外部缓存() {
        for redirect_parent in [false, true] {
            let fixture = UpdateDependencyFixture::new();
            let game_root = fixture.root.join("game");
            let outside = fixture.root.join("outside");
            let link = game_root.join("launcher-data");
            let link = if redirect_parent {
                link
            } else {
                link.join("mod-meta-cache")
            };
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            let outside_cache = if redirect_parent {
                outside.join("mod-meta-cache")
            } else {
                outside.clone()
            };
            std::fs::create_dir_all(&outside_cache).unwrap();
            let external_file = outside_cache.join("test.json");
            let original = serde_json::to_vec(&meta_cache_fixture("external.jar")).unwrap();
            std::fs::write(&external_file, &original).unwrap();
            create_meta_cache_test_junction(&link, &outside);
            assert!(super::load_meta_cache(&game_root, "test").files.is_empty());
            assert!(
                super::save_meta_cache(&game_root, "test", &meta_cache_fixture("new.jar")).is_err()
            );
            assert_eq!(std::fs::read(&external_file).unwrap(), original);
            assert_eq!(std::fs::read_dir(&outside_cache).unwrap().count(), 1);
            std::fs::remove_dir(&link).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn meta_cache_windows目录联接拒绝在外部创建缓存目录() {
        let fixture = UpdateDependencyFixture::new();
        let game_root = fixture.root.join("game");
        let outside = fixture.root.join("outside");
        std::fs::create_dir_all(&game_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = game_root.join("launcher-data");
        create_meta_cache_test_junction(&link, &outside);
        assert!(
            super::save_meta_cache(&game_root, "test", &meta_cache_fixture("new.jar")).is_err()
        );
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir(&link).unwrap();
    }

    fn write_descriptor_jar(path: &std::path::Path, descriptors: &[(&str, &str)]) {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, content) in descriptors {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }

    struct UpdateDependencyFixture {
        root: std::path::PathBuf,
        mods: std::path::PathBuf,
    }

    impl UpdateDependencyFixture {
        fn new() -> Self {
            let root = dependency_fixture_dir();
            let mods = root.join("versions/test/mods");
            std::fs::create_dir_all(&mods).unwrap();
            Self { root, mods }
        }

        fn version_json(&self, name: &str, value: &serde_json::Value) {
            let directory = self.root.join("versions").join(name);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join(format!("{name}.json")),
                serde_json::to_vec(value).unwrap(),
            )
            .unwrap();
        }

        fn library_jar(&self, coordinate: &str, descriptors: &[(&str, &str)]) {
            let path = self.root.join("libraries").join(
                crate::installer::safe_maven_path(&crate::installer::maven_name_to_path(
                    coordinate,
                ))
                .unwrap(),
            );
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            write_descriptor_jar(&path, descriptors);
        }

        fn installed(&self, name: &str, descriptor: &str) -> std::path::PathBuf {
            let path = self.mods.join(name);
            write_descriptor_jar(&path, &[("fabric.mod.json", descriptor)]);
            path
        }

        fn replacement(
            &self,
            old: &str,
            target: &str,
            descriptor: &str,
        ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
            let temporary = self.root.join(format!("{}.tmp", target));
            write_descriptor_jar(&temporary, &[("fabric.mod.json", descriptor)]);
            (self.mods.join(old), temporary, self.mods.join(target))
        }

        fn validate(
            &self,
            replacements: &[(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)],
        ) -> Result<(), String> {
            super::validate_mod_update_dependencies(
                &self.root,
                "test",
                "fabric",
                "1.20.1",
                replacements,
                &Default::default(),
            )
        }
    }

    impl Drop for UpdateDependencyFixture {
        fn drop(&mut self) {
            let root = self.root.canonicalize().unwrap();
            assert_eq!(
                root.parent(),
                Some(std::env::temp_dir().canonicalize().unwrap().as_path())
            );
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-active-mods-"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    fn metadata_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn declare_fixture_jars(bytes: Vec<u8>, jars: &[(&str, &str, &str)]) -> Vec<u8> {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut entries = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let name = entry.name().to_string();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            entries.push((name, bytes));
        }
        let metadata = serde_json::json!({"jars": jars.iter().map(|(path, id, version)| {
            serde_json::json!({"identifier":{"group":"fixture","artifact":id},
                "version":{"artifactVersion":version,"range":"[0,)"}, "path":path})
        }).collect::<Vec<_>>()});
        entries.push((
            "META-INF/jarjar/metadata.json".to_string(),
            serde_json::to_vec(&metadata).unwrap(),
        ));
        metadata_zip(
            &entries
                .iter()
                .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
                .collect::<Vec<_>>(),
        )
    }

    fn write_dependency_budget_jar(path: &std::path::Path, id: &str, embedded_count: usize) {
        let mut entries = Vec::new();
        let mut jars = Vec::new();
        for index in 0..embedded_count {
            let name = format!("META-INF/jars/{index}.jar");
            let descriptor = serde_json::json!({
                "id": format!("{id}_nested_{index}"), "version": "1"
            })
            .to_string();
            entries.push((
                name.clone(),
                metadata_zip(&[("fabric.mod.json", descriptor.as_bytes())]),
            ));
            jars.push(serde_json::json!({"file": name}));
        }
        let descriptor =
            serde_json::json!({"schemaVersion":1, "id": id, "version": "1", "jars": jars});
        entries.push((
            "fabric.mod.json".to_string(),
            serde_json::to_vec(&descriptor).unwrap(),
        ));
        let entries = entries
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect::<Vec<_>>();
        std::fs::write(path, metadata_zip(&entries)).unwrap();
    }

    #[test]
    fn 更新依赖预算不重复计入新旧文件() {
        for target in ["old.jar", "renamed.jar"] {
            let fixture = UpdateDependencyFixture::new();
            let old = fixture.mods.join("old.jar");
            let staged = fixture.root.join("new.tmp");
            write_dependency_budget_jar(&fixture.mods.join("peer.jar"), "peer", 100);
            write_dependency_budget_jar(&old, "updated", 100);
            write_dependency_budget_jar(&staged, "updated", 100);
            // 操作前后各有 200 个内嵌包，不能按新旧并集的 300 个误拒绝。
            fixture
                .validate(&[(old, staged, fixture.mods.join(target))])
                .unwrap();
        }
    }

    #[test]
    fn 更新依赖预算仍累计未替换文件并执行上限() {
        for (count, accepted) in [(106, true), (107, false)] {
            let fixture = UpdateDependencyFixture::new();
            let old = fixture.mods.join("old.jar");
            let staged = fixture.root.join("new.tmp");
            write_dependency_budget_jar(&fixture.mods.join("peer.jar"), "peer", 150);
            write_dependency_budget_jar(&old, "updated", 100);
            write_dependency_budget_jar(&staged, "updated", count);
            let result = fixture.validate(&[(old.clone(), staged, old)]);
            assert_eq!(result.is_ok(), accepted, "{count}: {result:?}");
            if !accepted {
                assert!(result
                    .unwrap_err()
                    .contains("内嵌 JAR 累计数量超过检测限制"));
            }
        }
    }

    #[test]
    fn 下载依赖预算重复创建记录及同名替换只扣一次() {
        for target in ["old.jar", "renamed.jar"] {
            let fixture = UpdateDependencyFixture::new();
            let original = fixture.mods.join("old.jar");
            let current = fixture.mods.join(target);
            let backup = fixture.root.join("old.backup");
            write_dependency_budget_jar(&fixture.mods.join("peer.jar"), "peer", 100);
            write_dependency_budget_jar(&current, "updated", 100);
            write_dependency_budget_jar(&backup, "updated", 100);
            super::validate_mod_download_dependencies(
                &fixture.root,
                "test",
                "fabric",
                "1.20.1",
                &[current.clone(), current],
                &[(original, backup)],
                &Default::default(),
            )
            .unwrap();
        }
    }

    #[test]
    fn 在线替换合并旧文件时分别保留各自已有的依赖问题() {
        let fixture = UpdateDependencyFixture::new();
        let first_backup = fixture.root.join("first.backup");
        let second_backup = fixture.root.join("second.backup");
        let combined = fixture.mods.join("combined.jar");
        let descriptor = |id: &str, requirement: &str| {
            format!("[[mods]]\nmodId='{id}'\nversion='1'\n[[dependencies.{id}]]\nmodId='{id}_api'\nmandatory=true\nversionRange='{requirement}'\n")
        };
        let first = descriptor("first", "[1,)");
        let second = descriptor("second", "[1,)");
        write_descriptor_jar(&first_backup, &[("META-INF/mods.toml", &first)]);
        write_descriptor_jar(&second_backup, &[("META-INF/mods.toml", &second)]);
        let replacements = [
            (fixture.mods.join("first.jar"), first_backup),
            (fixture.mods.join("second.jar"), second_backup),
        ];
        let check = |strict_previous| {
            super::validate_mod_file_changes(
                &fixture.root,
                "test",
                "forge",
                "1.20.1",
                std::slice::from_ref(&combined),
                &replacements,
                strict_previous,
                &Default::default(),
            )
        };

        write_descriptor_jar(&combined, &[("META-INF/mods.toml", &format!("{first}{second}"))]);
        for strict_previous in [true, false] {
            assert!(check(strict_previous).is_ok());
        }

        let second = descriptor("second", "[2,)");
        write_descriptor_jar(&combined, &[("META-INF/mods.toml", &format!("{first}{second}"))]);
        let error = check(true).err().unwrap();
        assert!(error.contains("second_api"), "{error}");
        assert!(!error.contains("first_api"), "{error}");
    }

    #[test]
    fn 仅未变的坏_mod文件可以跳过依赖解析() {
        let fixture = UpdateDependencyFixture::new();
        let broken = fixture.mods.join("broken.jar");
        let new_mod = fixture.mods.join("new.jar");
        std::fs::write(&broken, b"damaged").unwrap();
        write_dependency_budget_jar(&new_mod, "new", 1);
        super::validate_mod_download_dependencies(
            &fixture.root,
            "test",
            "fabric",
            "1.20.1",
            std::slice::from_ref(&new_mod),
            &[],
            &Default::default(),
        )
        .unwrap();
        let error = super::validate_mod_download_dependencies(
            &fixture.root,
            "test",
            "fabric",
            "1.20.1",
            &[broken],
            &[],
            &Default::default(),
        )
        .unwrap_err();
        assert!(error.contains("broken.jar"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_旧_mod被占用时拒绝在线替换和提交() {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = UpdateDependencyFixture::new();
        let old = fixture.mods.join("locked.jar");
        let new = fixture.mods.join("new.jar");
        write_dependency_budget_jar(&old, "old", 1);
        write_dependency_budget_jar(&new, "new", 1);
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&old).unwrap();
        let error = super::read_active_primary_mod_ids_for_replacement(
            &fixture.mods, &new, "fabric", "1.20.1",
        ).err().unwrap();
        assert!(error.contains("locked.jar"), "{error}");
        let validate = || super::validate_mod_download_dependencies(
            &fixture.root, "test", "fabric", "1.20.1",
            std::slice::from_ref(&new), &[], &Default::default(),
        );
        let error = validate().unwrap_err();
        assert!(error.contains("locked.jar"), "{error}");
        drop(held);
        assert!(validate().is_ok());
    }

    #[test]
    fn 另一加载器的损坏描述符不会隐藏有效的待替换身份() {
        let fixture = UpdateDependencyFixture::new();
        let old = fixture.mods.join("old.jar");
        let candidate = fixture.mods.join("candidate.jar");
        write_descriptor_jar(&old, &[
            ("fabric.mod.json", r#"{"schemaVersion":1,"id":"shared","version":"1"}"#),
            ("META-INF/mods.toml", "[invalid"),
        ]);
        write_descriptor_jar(&candidate, &[
            ("fabric.mod.json", r#"{"schemaVersion":1,"id":"shared","version":"2"}"#),
        ]);
        let identities = super::read_active_primary_mod_ids_for_replacement(
            &fixture.mods, &candidate, "fabric", "1.20.1",
        ).unwrap();
        assert!(identities.get(&old).unwrap().ids.contains("shared"));
        assert!(identities.get(&candidate).unwrap().ids.contains("shared"));
        drop(identities);
        let error = super::validate_mod_download_dependencies(
            &fixture.root, "test", "fabric", "1.20.1", &[candidate], &[], &Default::default(),
        ).unwrap_err();
        assert!(error.contains("shared"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_旧版_forge的不可读_zip需要警告但普通_zip不会算作_mod() {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = UpdateDependencyFixture::new();
        let archive = fixture.mods.join("ordinary.zip");
        write_descriptor_jar(&archive, &[("settings.txt", "settings")]);
        let (files, warnings) = super::scan_mod_archives(&fixture.mods, true).unwrap();
        assert!(files.is_empty() && warnings.is_empty());
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&archive).unwrap();
        let (files, warnings) = super::scan_mod_archives(&fixture.mods, true).unwrap();
        assert!(files.is_empty());
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].file, "ordinary.zip");
        assert!(super::list_jar_files(&fixture.mods, true).is_err());
        drop(held);
    }

    #[test]
    fn 下载依赖预算先移除所有新版本再恢复旧集合() {
        let fixture = UpdateDependencyFixture::new();
        let mut replacements = Vec::new();
        for (id, current_count, old_count) in [("first", 60, 140), ("second", 140, 60)] {
            let current = fixture.mods.join(format!("{id}.jar"));
            let backup = fixture.root.join(format!("{id}.backup"));
            write_dependency_budget_jar(&current, id, current_count);
            write_dependency_budget_jar(&backup, id, old_count);
            replacements.push((current, backup));
        }
        super::validate_mod_download_dependencies(
            &fixture.root,
            "test",
            "fabric",
            "1.20.1",
            &[],
            &replacements,
            &Default::default(),
        )
        .unwrap();
    }

    #[test]
    fn 下载依赖预算恢复旧集合时仍执行累计上限() {
        for (count, accepted) in [(106, true), (107, false)] {
            let fixture = UpdateDependencyFixture::new();
            let current = fixture.mods.join("current.jar");
            let backup = fixture.root.join("old.backup");
            write_dependency_budget_jar(&fixture.mods.join("peer.jar"), "peer", 150);
            write_dependency_budget_jar(&current, "updated", 100);
            write_dependency_budget_jar(&backup, "updated", count);
            let result = super::validate_mod_download_dependencies(
                &fixture.root,
                "test",
                "fabric",
                "1.20.1",
                &[],
                &[(current, backup)],
                &Default::default(),
            );
            assert_eq!(result.is_ok(), accepted, "{count}: {result:?}");
            if !accepted {
                assert!(result
                    .unwrap_err()
                    .contains("内嵌 JAR 累计数量超过检测限制"));
            }
        }
    }

    #[test]
    fn 依赖文件预算扣除保留三项真实开销并拒绝重复备份() {
        let fixture = UpdateDependencyFixture::new();
        let peer = fixture.mods.join("peer.jar");
        let removed = fixture.mods.join("removed.jar");
        write_dependency_budget_jar(&peer, "peer", 2);
        write_dependency_budget_jar(&removed, "removed", 3);
        let mut budget = ModArchiveBudget::default();
        let mut files = super::read_dependency_files(
            &fixture.mods,
            "fabric",
            false,
            &mut budget,
            &std::collections::HashSet::new(),
            None,
        )
        .unwrap();
        let expected = files["mods/peer.jar"].usage;
        assert!(expected.archive_entries > 0 && expected.expanded_size > 0);
        assert_eq!(expected.embedded_jars, 2);
        super::remove_dependency_file(&mut files, "mods/removed.jar", &mut budget).unwrap();
        super::remove_dependency_file(&mut files, "mods/removed.jar", &mut budget).unwrap();
        assert_eq!(budget.archive_entries, expected.archive_entries);
        assert_eq!(budget.expanded_size, expected.expanded_size);
        assert_eq!(budget.embedded_jars, expected.embedded_jars);
        let replacements = vec![(removed.clone(), removed); 2];
        let error = super::validate_mod_download_dependencies(
            &fixture.root,
            "test",
            "fabric",
            "1.20.1",
            &[],
            &replacements,
            &Default::default(),
        )
        .unwrap_err();
        assert!(error.contains("备份路径重复"), "{error}");
    }

    #[test]
    fn 替换身份扫描不因多个顶层jar累计声明大小而漏掉旧mod() {
        let fixture = UpdateDependencyFixture::new();
        let candidate = fixture.mods.join("candidate.part");
        let declared_size = (super::MAX_MOD_ARCHIVE_TOTAL_SIZE - 1024) as u32;
        assert!(u64::from(declared_size) * 9 > super::MAX_MOD_TASK_ARCHIVE_TOTAL_SIZE);
        let mut expected = HashMap::new();
        for index in 0..9 {
            let id = format!("fixture_mod_{index}");
            let descriptor = serde_json::json!({"id": id, "version": "1"}).to_string();
            let mut bytes = metadata_zip(&[
                ("fabric.mod.json", descriptor.as_bytes()),
                ("unused.bin", b"x"),
            ]);
            // 只改末个资源条目的目录声明；实际 JAR 很小，扫描不会展开这个无关资源。
            let directory_entry = bytes
                .windows(4)
                .rposition(|part| part == b"PK\x01\x02")
                .unwrap();
            bytes[directory_entry + 24..directory_entry + 28]
                .copy_from_slice(&declared_size.to_le_bytes());
            assert!(bytes.len() < 1024);
            let mut archive = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
            assert_eq!(
                archive.by_name("unused.bin").unwrap().size(),
                u64::from(declared_size)
            );
            let path = if index == 0 {
                candidate.clone()
            } else {
                fixture.mods.join(format!("old-{index}.jar"))
            };
            std::fs::write(&path, &bytes).unwrap();
            expected.insert(path, std::collections::HashSet::from([id]));
        }
        let actual = super::read_active_primary_mod_ids_for_replacement(
            &fixture.mods,
            &candidate,
            "fabric",
            "1.21.1",
        )
        .unwrap();
        let actual = actual.into_iter().map(|(path, file)| (path, file.ids)).collect::<HashMap<_, _>>();
        assert_eq!(actual, expected);
    }

    fn dependency_jar(
        loader: &str,
        id: &str,
        version: &str,
        dependencies: &[(&str, &str)],
        nested: &[(&str, Vec<u8>)],
    ) -> Vec<u8> {
        let (descriptor, text) = match loader {
            "fabric" => {
                let depends: serde_json::Map<String, serde_json::Value> = dependencies.iter()
                    .map(|(id, version)| (id.to_string(), serde_json::json!(version))).collect();
                ("fabric.mod.json", serde_json::json!({
                    "schemaVersion":1, "id": id, "version": version, "depends": depends,
                    "jars": nested.iter().map(|(path, _)| serde_json::json!({"file":path})).collect::<Vec<_>>()
                }).to_string())
            }
            "quilt" => ("quilt.mod.json", serde_json::json!({"quilt_loader": {
                "id": id, "version": version,
                "depends": dependencies.iter().map(|(id, version)| serde_json::json!({"id":id,"versions":version})).collect::<Vec<_>>(),
                "jars": nested.iter().map(|(path, _)| path).collect::<Vec<_>>()
            }}).to_string()),
            _ => {
                let mut text = format!("[[mods]]\nmodId='{id}'\nversion='{version}'");
                for (dependency, requirement) in dependencies {
                    text.push_str(&format!("\n[[dependencies.{id}]]\nmodId='{dependency}'\nmandatory=true\nversionRange='{requirement}'"));
                }
                (if loader == "forge" { "META-INF/mods.toml" } else { "META-INF/neoforge.mods.toml" }, text)
            }
        };
        let mut entries = vec![(descriptor, text.as_bytes())];
        entries.extend(nested.iter().map(|(path, bytes)| (*path, bytes.as_slice())));
        metadata_zip(&entries)
    }

    fn jarjar_fixture(loader: &str, id: &str, nested: &[(&str, &str, &str, Vec<u8>)]) -> Vec<u8> {
        let descriptor = if loader == "forge" {
            "META-INF/mods.toml"
        } else {
            "META-INF/neoforge.mods.toml"
        };
        let text = format!("[[mods]]\nmodId='{id}'\nversion='2'");
        let paths: Vec<_> = (0..nested.len())
            .map(|index| format!("META-INF/jarjar/{index}.jar"))
            .collect();
        let metadata = serde_json::json!({"jars": nested.iter().enumerate().map(|(index, (artifact, version, range, _))| {
            serde_json::json!({
                "identifier":{"group":"fixture","artifact":artifact},
                "version":{"artifactVersion":version,"range":range},
                "path":paths[index]
            })
        }).collect::<Vec<_>>()}).to_string();
        let mut entries = vec![
            (descriptor, text.as_bytes()),
            ("META-INF/jarjar/metadata.json", metadata.as_bytes()),
        ];
        entries.extend(
            nested
                .iter()
                .enumerate()
                .map(|(index, (_, _, _, bytes))| (paths[index].as_str(), bytes.as_slice())),
        );
        metadata_zip(&entries)
    }

    fn parse_fixture_jar(bytes: Vec<u8>, file: &str, loader: &str) -> Vec<ModMetadata> {
        super::parse_zip_archive(
            &mut zip::ZipArchive::new(Cursor::new(bytes)).unwrap(),
            file,
            loader,
            &mut ModArchiveBudget::default(),
        )
        .unwrap()
    }

    #[test]
    fn fabric_api_模块必须真实存在且版本和子依赖均满足才允许下载更新() {
        for (module_version, nested_dependency, expected_missing) in [
            (None, false, Some("fabric-api-base")),
            (Some("1.0.0"), false, Some("fabric-api-base")),
            (Some("2.0.0"), false, None),
            (Some("2.0.0"), true, Some("module_external")),
        ] {
            let fixture = UpdateDependencyFixture::new();
            let mut nested = Vec::new();
            if let Some(version) = module_version {
                let dependencies = if nested_dependency {
                    vec![("module_external", ">=3")]
                } else {
                    Vec::new()
                };
                nested.push((
                    "META-INF/jars/base.jar",
                    dependency_jar("fabric", "fabric-api-base", version, &dependencies, &[]),
                ));
            }
            let api = dependency_jar("fabric", "fabric-api", "99.0.0", &[], &nested);
            std::fs::write(fixture.mods.join("api.jar"), &api).unwrap();
            let consumer = dependency_jar(
                "fabric",
                "consumer",
                "2.0.0",
                &[("fabric-api-base", ">=2.0.0")],
                &[],
            );
            let consumer_path = fixture.mods.join("consumer.jar");
            std::fs::write(&consumer_path, &consumer).unwrap();
            let mut metadata = parse_fixture_jar(api, "mods/api.jar", "fabric");
            metadata.extend(parse_fixture_jar(
                consumer.clone(),
                "mods/consumer.jar",
                "fabric",
            ));
            let issues = detect_missing_dependencies(&metadata, &HashMap::new());
            assert_eq!(
                issues
                    .iter()
                    .map(|issue| issue.dependency_id.as_str())
                    .collect::<Vec<_>>(),
                expected_missing.into_iter().collect::<Vec<_>>(),
            );
            let downloaded = super::validate_mod_download_dependencies(
                &fixture.root,
                "test",
                "fabric",
                "1.20.1",
                std::slice::from_ref(&consumer_path),
                &[],
                &Default::default(),
            );
            if let Some(expected) = expected_missing {
                assert!(downloaded.unwrap_err().contains(expected));
            } else {
                downloaded.unwrap();
            }
            let original = dependency_jar("fabric", "consumer", "1.0.0", &[], &[]);
            std::fs::write(&consumer_path, &original).unwrap();
            let temporary = fixture.root.join("consumer.tmp");
            std::fs::write(&temporary, consumer).unwrap();
            let replacement = (
                consumer_path.clone(),
                temporary,
                fixture.mods.join("consumer-2.jar"),
            );
            let updated = fixture.validate(std::slice::from_ref(&replacement));
            if let Some(expected) = expected_missing {
                assert!(updated.unwrap_err().contains(expected));
            } else {
                updated.unwrap();
            }
            assert_eq!(std::fs::read(consumer_path).unwrap(), original);
            assert!(!replacement.2.exists());
        }
    }

    #[test]
    fn fabric_别名仅使用真实声明且仍检查版本() {
        for (provides, requirement, allowed) in [
            (true, ">=0.90", true),
            (true, ">=1", false),
            (false, "*", false),
        ] {
            let api = serde_json::json!({
                "id": "fabric-api", "version": "0.92.0",
                "schemaVersion": 1,
                "provides": if provides { vec!["fabric"] } else { Vec::<&str>::new() }
            })
            .to_string();
            let mut metadata = parse_fixture_jar(
                metadata_zip(&[("fabric.mod.json", api.as_bytes())]),
                "api.jar",
                "fabric",
            );
            metadata.extend(parse_fixture_jar(
                dependency_jar("fabric", "consumer", "1", &[("fabric", requirement)], &[]),
                "consumer.jar",
                "fabric",
            ));
            assert_eq!(
                detect_missing_dependencies(&metadata, &HashMap::new()).is_empty(),
                allowed
            );
        }
    }

    #[test]
    fn minecraft快照和预发布按fabric实际版本规范化() {
        for (raw, expected) in [
            ("24w14a", "1.20.5-alpha.24.14.a"),
            ("23w51b", "1.20.5-alpha.23.51.b"),
            ("18w47b", "1.14-alpha.18.47.b"),
            ("20w06a", "1.16-alpha.20.6.a"),
            ("1.20.5-pre-2", "1.20.5-beta.2"),
            ("1.20.5-rc-1", "1.20.5-rc.1"),
            ("1.20.5-pre2", "1.20.5-beta.2"),
            ("1.20.5 Pre-Release 2", "1.20.5-beta.2"),
            ("1.20.5-rc1", "1.20.5-rc.1"),
            ("1.16-pre8", "1.16-rc.8"),
            ("1.16-rc1", "1.16-rc.9"),
            ("1.16.1-pre1", "1.16.1-beta.1"),
            ("26.1-snapshot-1", "26.1-alpha.1"),
            ("26.1-pre-1", "26.1-pre.1"),
            ("26.1-rc-1", "26.1-rc.1"),
            ("26w14a", "26.1.1-alpha.26.14.a"),
            ("24w14potato", "1.20.5-alpha.24.12.potato"),
            ("25w14craftmine", "1.21.6-alpha.25.14.craftmine"),
            ("25w45a_unobfuscated", "1.21.11-alpha.25.45.a+unobfuscated"),
            ("1.21.11-pre1_unobfuscated", "1.21.11-beta.1+unobfuscated"),
            ("1.21.11-rc1_unobfuscated", "1.21.11-rc.1+unobfuscated"),
            ("1.21.11_unobfuscated", "1.21.11+unobfuscated"),
            ("27w14a_unobfuscated", "27w14a_unobfuscated"),
            ("1.20.5", "1.20.5"),
            ("27w14a", "27w14a"),
            ("24w17a", "24w17a"),
            ("24w99a", "24w99a"),
        ] {
            assert_eq!(
                super::normalize_fabric_minecraft_version(raw, None),
                expected,
                "{raw}"
            );
        }
        assert!(version_matches_requirement("1.16-rc.8", "<1.16-rc.9"));
        assert!(!version_matches_requirement("1.20.5-beta.2", ">=1.20.5"));
    }

    #[test]
    fn 自动api对快照预发布兼容范围和原始id采用同一规则() {
        let fixture = UpdateDependencyFixture::new();
        let path = fixture.root.join("api.tmp");
        for (raw, requirement, accepted) in [
            ("24w14a", ">=1.20.5- <1.20.6-", true),
            ("24w14a", ">=1.20.5", false),
            ("24w14a", ">=1.21-", false),
            ("24w14a", "24w14a", false),
            ("24w14a", "1.20.5-alpha.24.14.a", true),
            ("1.20.5-pre2", ">=1.20.5-beta.2 <1.20.5-rc.1", true),
            ("1.20.5-pre2", ">=1.20.5-rc.1", false),
            ("1.20.5-pre2", "1.20.5-pre2", false),
            ("1.20.5-rc1", ">=1.20.5-rc.1 <1.20.5", true),
            ("26.1-pre-1", ">=26.1-pre.1 <26.1-rc.1", true),
            ("26.1-pre-1", ">=26.1", false),
            ("25w45a_unobfuscated", ">=1.21.11- <1.21.12-", true),
            ("25w45a_unobfuscated", ">=1.21.11", false),
            (
                "1.21.11-pre1_unobfuscated",
                ">=1.21.11-beta.1 <1.21.11-rc.1",
                true,
            ),
            ("27w14a", ">=1.20.5-", false),
            ("27w14a", "27w14a", true),
        ] {
            std::fs::write(
                &path,
                dependency_jar(
                    "fabric",
                    "fabric-api",
                    "1",
                    &[("minecraft", requirement)],
                    &[],
                ),
            )
            .unwrap();
            let result = super::validate_fabric_api_runtime(&path, raw, "0.16.10", None);
            assert_eq!(result.is_ok(), accepted, "{raw} {requirement}: {result:?}");
        }
    }

    #[test]
    fn 快照与预发布依赖在检测下载和更新入口一致() {
        for loader in ["fabric", "quilt"] {
            for (raw, requirement, accepted) in [
                ("24w14a", ">=1.20.5- <1.20.6-", true),
                ("24w14a", ">=1.20.5", false),
                ("24w14a", ">=1.21-", false),
                ("1.20.5-pre2", ">=1.20.5-beta.2 <1.20.5-rc.1", true),
                ("1.20.5-pre2", ">=1.20.5-rc.1", false),
                ("1.20.5-rc1", ">=1.20.5-rc.1 <1.20.5", true),
                ("26.1-pre-1", ">=26.1-pre.1 <26.1-rc.1", true),
            ] {
                let fixture = UpdateDependencyFixture::new();
                let candidate = dependency_jar(
                    "fabric",
                    "consumer",
                    "2",
                    &[("minecraft", requirement)],
                    &[],
                );
                let path = fixture.mods.join("consumer.jar");
                std::fs::write(&path, &candidate).unwrap();
                let runtime = super::detect_instance_runtime_versions(
                    &fixture.root,
                    "test",
                    raw,
                    loader,
                    None,
                );
                let metadata = parse_fixture_jar(candidate.clone(), "mods/consumer.jar", loader);
                assert_eq!(
                    detect_missing_dependencies(&metadata, &runtime).is_empty(),
                    accepted,
                    "{loader} {raw}"
                );
                let downloaded = super::validate_mod_download_dependencies(
                    &fixture.root,
                    "test",
                    loader,
                    raw,
                    std::slice::from_ref(&path),
                    &[],
                    &Default::default(),
                );
                assert_eq!(
                    downloaded.is_ok(),
                    accepted,
                    "{loader} {raw}: {downloaded:?}"
                );
                let original = dependency_jar("fabric", "consumer", "1", &[], &[]);
                std::fs::write(&path, &original).unwrap();
                let temporary = fixture.root.join("consumer.tmp");
                std::fs::write(&temporary, &candidate).unwrap();
                let target = fixture.mods.join("consumer-2.jar");
                let updated = super::validate_mod_update_dependencies(
                    &fixture.root,
                    "test",
                    loader,
                    raw,
                    &[(path.clone(), temporary, target.clone())],
                    &Default::default(),
                );
                assert_eq!(updated.is_ok(), accepted, "{loader} {raw}: {updated:?}");
                assert_eq!(std::fs::read(path).unwrap(), original);
                assert!(!target.exists());
            }
        }
    }

    #[test]
    fn minecraft目标版本优先读取启动继承的实际客户端() {
        let fixture = UpdateDependencyFixture::new();
        fixture.version_json(
            "test",
            &serde_json::json!({"inheritsFrom": "client", "mcVersion": "27w14a"}),
        );
        fixture.version_json("client", &serde_json::json!({}));
        let client = fixture.root.join("versions/client/client.jar");
        write_descriptor_jar(
            &client,
            &[("version.json", r#"{"id":"27w14a","release_target":"27.2"}"#)],
        );
        let unused_child = fixture.root.join("versions/test/test.jar");
        write_descriptor_jar(
            &unused_child,
            &[("version.json", r#"{"id":"27w14a","release_target":"99.0"}"#)],
        );
        let runtime = super::detect_instance_runtime_versions(
            &fixture.root,
            "test",
            "27w14a",
            "fabric",
            None,
        );
        assert_eq!(runtime["minecraft"], vec!["27.2-alpha.27.14.a"]);
        let api = fixture.root.join("api.tmp");
        std::fs::write(
            &api,
            dependency_jar(
                "fabric",
                "fabric-api",
                "1",
                &[("minecraft", ">=27.2- <27.3-")],
                &[],
            ),
        )
        .unwrap();
        super::validate_fabric_api_runtime(&api, "27w14a", "0.16.10", Some(&client)).unwrap();
        assert!(super::validate_fabric_api_runtime(&api, "27w14a", "0.16.10", None).is_err());
        write_descriptor_jar(
            &client,
            &[(
                "version.json",
                r#"{"id":"24w14a","release_target":"1.20.6"}"#,
            )],
        );
        let runtime = super::detect_instance_runtime_versions(
            &fixture.root,
            "test",
            "24w14a",
            "fabric",
            None,
        );
        assert_eq!(runtime["minecraft"], vec!["1.20.6-alpha.24.14.a"]);
        assert!(super::read_minecraft_release_target(&client, "27w14a").is_none());
    }

    #[test]
    fn minecraft目标版本不接受坏包超限或无效正式版() {
        let fixture = UpdateDependencyFixture::new();
        let client = fixture.root.join("client.jar");
        for descriptor in [
            r#"{"id":"27w14a","release_target":"27.2-beta"}"#.to_string(),
            r#"{"id":"27w14a","release_target":"../27.2"}"#.to_string(),
            format!(
                r#"{{"id":"27w14a","release_target":"27.2","padding":"{}"}}"#,
                "x".repeat(65_536)
            ),
        ] {
            write_descriptor_jar(&client, &[("version.json", &descriptor)]);
            assert!(super::read_minecraft_release_target(&client, "27w14a").is_none());
        }
        std::fs::write(&client, b"invalid jar").unwrap();
        assert!(super::read_minecraft_release_target(&client, "27w14a").is_none());
        let mut runtime = HashMap::new();
        super::insert_fabric_minecraft_version(&mut runtime, "27w14a", Some(&client));
        assert_eq!(runtime["minecraft"], vec!["27w14a"]);
        assert!(!dependency_is_satisfied(
            "minecraft",
            ">=1",
            &HashMap::new(),
            &runtime
        ));
        assert!(dependency_is_satisfied(
            "minecraft",
            "27w14a",
            &HashMap::new(),
            &runtime
        ));
    }

    #[test]
    fn 自动安装_api_校验真实根身份及mc_loader和内嵌依赖() {
        let fixture = UpdateDependencyFixture::new();
        let path = fixture.root.join("api.tmp");
        for id in ["fabric-api", "fabric"] {
            let api = dependency_jar(
                "fabric",
                id,
                "0.92.0",
                &[
                    ("minecraft", ">=1.20 <1.20.2"),
                    ("fabricloader", ">=0.16.10"),
                    ("java", ">=17"),
                ],
                &[],
            );
            std::fs::write(&path, api).unwrap();
            super::validate_fabric_api_runtime(&path, "1.20.1", "0.16.10", None).unwrap();
            assert!(
                super::validate_fabric_api_runtime(&path, "1.20.1", "0.14.21", None)
                    .unwrap_err()
                    .contains("fabricloader")
            );
            assert!(
                super::validate_fabric_api_runtime(&path, "1.21.1", "0.16.10", None)
                    .unwrap_err()
                    .contains("minecraft")
            );
        }
        for descriptor in [
            r#"{"schemaVersion":1, "id":"other","version":"1","provides":["fabric-api"]}"#,
            r#"{"schemaVersion":1, "id":"fabric-api","version":"1","environment":"server"}"#,
            r#"{"id":"fabric-api"}"#,
        ] {
            write_descriptor_jar(&path, &[("fabric.mod.json", descriptor)]);
            assert!(
                super::validate_fabric_api_runtime(&path, "1.20.1", "0.16.10", None)
                    .unwrap_err()
                    .contains("不是可用的 Fabric API")
            );
        }
        let inner = dependency_jar("fabric", "fabric-api", "1", &[], &[]);
        std::fs::write(
            &path,
            dependency_jar(
                "fabric",
                "carrier",
                "1",
                &[],
                &[("META-INF/jars/api.jar", inner)],
            ),
        )
        .unwrap();
        assert!(
            super::validate_fabric_api_runtime(&path, "1.20.1", "0.16.10", None)
                .unwrap_err()
                .contains("不是可用的 Fabric API")
        );
        let inner = dependency_jar(
            "fabric",
            "fabric-api-base",
            "1",
            &[("fabricloader", ">=0.17")],
            &[],
        );
        std::fs::write(
            &path,
            dependency_jar(
                "fabric",
                "fabric-api",
                "1",
                &[("fabric-api-base", "*")],
                &[("META-INF/jars/base.jar", inner)],
            ),
        )
        .unwrap();
        assert!(
            super::validate_fabric_api_runtime(&path, "1.20.1", "0.16.10", None)
                .unwrap_err()
                .contains("fabricloader")
        );
        super::validate_fabric_api_runtime(&path, "1.20.1", "0.17.0", None).unwrap();
        assert!(super::validate_fabric_api_runtime(&path, "", "0.17.0", None).is_err());
        std::fs::write(&path, b"invalid jar").unwrap();
        assert!(super::validate_fabric_api_runtime(&path, "1.20.1", "0.17.0", None).is_err());
    }

    #[test]
    fn jarjar无顶层依赖仍检查选中内嵌包并阻止更新() {
        for loader in ["forge", "neoforge"] {
            let fixture = UpdateDependencyFixture::new();
            let old = fixture.mods.join("main.jar");
            let original = dependency_jar(loader, "main", "1", &[], &[]);
            std::fs::write(&old, &original).unwrap();
            let inner = dependency_jar(loader, "inner", "1", &[("external_api", "[2,)")], &[]);
            let bytes = jarjar_fixture(loader, "main", &[("inner", "1", "[1,)", inner)]);
            let metadata = parse_fixture_jar(bytes.clone(), "mods/main.jar", loader);
            let issues = detect_missing_dependencies(&metadata, &HashMap::new());
            assert_eq!(issues.len(), 1, "{loader}");
            assert_eq!(issues[0].mod_id, "inner");
            assert_eq!(issues[0].dependency_id, "external_api");
            let temporary = fixture.root.join("main.tmp");
            std::fs::write(&temporary, bytes).unwrap();
            let replacements = [(old.clone(), temporary, fixture.mods.join("main-2.jar"))];
            assert!(super::validate_mod_update_dependencies(
                &fixture.root,
                "test",
                loader,
                "1.20.1",
                &replacements,
                &Default::default(),
            )
            .unwrap_err()
            .contains("inner 需要 external_api"));
            assert_eq!(std::fs::read(&old).unwrap(), original);
            std::fs::write(
                fixture.mods.join("api.jar"),
                dependency_jar(loader, "external_api", "2", &[], &[]),
            )
            .unwrap();
            super::validate_mod_update_dependencies(
                &fixture.root,
                "test",
                loader,
                "1.20.1",
                &replacements,
                &Default::default(),
            )
            .unwrap();
        }
    }

    #[test]
    fn jarjar仅选坐标范围交集内最高版本且冲突必须报告() {
        for loader in ["forge", "neoforge"] {
            let old = dependency_jar(loader, "inner", "1", &[("old_missing", "*")], &[]);
            let new = dependency_jar(loader, "inner", "2", &[], &[]);
            let first = jarjar_fixture(loader, "first", &[("shared", "1", "[1,3)", old)]);
            let second = jarjar_fixture(loader, "second", &[("shared", "2", "[1,3)", new.clone())]);
            let mut mods = parse_fixture_jar(first, "mods/first.jar", loader);
            mods.extend(parse_fixture_jar(second, "mods/second.jar", loader));
            assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
            let root = dependency_jar(loader, "inner", "1", &[("root_missing", "*")], &[]);
            let mut with_root = mods.clone();
            with_root.extend(parse_fixture_jar(root, "mods/inner.jar", loader));
            assert_eq!(
                detect_missing_dependencies(&with_root, &HashMap::new())[0].dependency_id,
                "root_missing"
            );
            mods[0].embedded_mods[0]
                .jarjar
                .as_mut()
                .unwrap()
                .version_req = "[1,2)".to_string();
            mods[1].embedded_mods[0]
                .jarjar
                .as_mut()
                .unwrap()
                .version_req = "[2,3)".to_string();
            let issues = detect_missing_dependencies(&mods, &HashMap::new());
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].dependency_id, "JarJar fixture:shared");
            let unlisted = dependency_jar(loader, "unused", "1", &[("unused_missing", "*")], &[]);
            let outer = dependency_jar(
                loader,
                "main",
                "1",
                &[],
                &[("META-INF/jars/unused.jar", unlisted)],
            );
            assert!(detect_missing_dependencies(
                &parse_fixture_jar(outer, "mods/unlisted.jar", loader),
                &HashMap::new()
            )
            .is_empty());
        }
    }

    #[test]
    fn jarjar选中同包全部mod并递归选择内嵌坐标() {
        for loader in ["forge", "neoforge"] {
            let descriptor = if loader == "forge" {
                "META-INF/mods.toml"
            } else {
                "META-INF/neoforge.mods.toml"
            };
            let inner = metadata_zip(&[(descriptor, b"[[mods]]\nmodId='inner'\nversion='1'\n[[mods]]\nmodId='second'\nversion='1'\n[[dependencies.second]]\nmodId='second_api'\nmandatory=true\nversionRange='*'")]);
            let outer = jarjar_fixture(loader, "main", &[("bundle", "1", "[1,)", inner)]);
            let issues = detect_missing_dependencies(
                &parse_fixture_jar(outer, "mods/main.jar", loader),
                &HashMap::new(),
            );
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].mod_id, "second");
            let leaf = dependency_jar(loader, "leaf", "1", &[("leaf_api", "*")], &[]);
            let inner = jarjar_fixture(loader, "inner", &[("leaf", "1", "[1,)", leaf)]);
            let outer = jarjar_fixture(loader, "main", &[("inner", "1", "[1,)", inner)]);
            let issues = detect_missing_dependencies(
                &parse_fixture_jar(outer, "mods/main.jar", loader),
                &HashMap::new(),
            );
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].dependency_id, "leaf_api");
        }
    }

    #[test]
    fn quilt备选组保留版本并可选择内嵌候选() {
        let json = serde_json::json!({"quilt_loader":{
            "id":"main", "version":"2",
            "depends":[["api_a", [{"id":"api_b","versions":">=2"}]]]
        }});
        let mut mods = parse_quilt_value("mods/main.jar", &json);
        assert_eq!(detect_missing_dependencies(&mods, &HashMap::new()).len(), 1);
        let old = parse_quilt_value(
            "mods/api.jar",
            &serde_json::json!({"quilt_loader":{"id":"api_b","version":"1"}}),
        );
        let new = parse_quilt_value(
            "mods/api.jar",
            &serde_json::json!({"quilt_loader":{"id":"api_b","version":"2"}}),
        );
        mods.extend(old.clone());
        assert_eq!(detect_missing_dependencies(&mods, &HashMap::new()).len(), 1);
        mods.pop();
        mods[0].embedded_mods = old;
        mods[0].embedded_mods.extend(new);
        assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
        mods[0].embedded_mods[1].dependencies = super::parse_fabric_value(
            "ignored.jar",
            &serde_json::json!({"schemaVersion":1,"id":"ignored","depends":{"api_b_required":"*"}}),
        )
        .remove(0)
        .dependencies;
        let issues = detect_missing_dependencies(&mods, &HashMap::new());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].dependency_id, "api_b_required");
    }

    #[test]
    fn quilt_unless校验版本及嵌套条件且候选参与求解() {
        let json = serde_json::json!({"quilt_loader":{
            "id":"main", "version":"2",
            "depends":[{"id":"primary_api","versions":">=3","unless":["other_api",{"id":"alternate_api","versions":">=2"}]}]
        }});
        let mut mods = parse_quilt_value("mods/main.jar", &json);
        let alternate = |version| {
            parse_quilt_value(
                "mods/alternate.jar",
                &serde_json::json!({"quilt_loader":{"id":"alternate_api","version":version}}),
            )
        };
        assert_eq!(detect_missing_dependencies(&mods, &HashMap::new()).len(), 1);
        mods.extend(alternate("1"));
        assert_eq!(detect_missing_dependencies(&mods, &HashMap::new()).len(), 1);
        mods.pop();
        mods[0].embedded_mods = alternate("2");
        assert!(detect_missing_dependencies(&mods, &HashMap::new()).is_empty());
        let nested = serde_json::json!({"quilt_loader":{
            "id":"main","depends":[{"id":"primary_api","unless":{"id":"alternate_api","unless":"fallback_api"}}]
        }});
        let mut nested_mods = parse_quilt_value("mods/main.jar", &nested);
        assert_eq!(
            detect_missing_dependencies(&nested_mods, &HashMap::new()).len(),
            1
        );
        nested_mods[0].embedded_mods = parse_quilt_value(
            "fallback.jar",
            &serde_json::json!({"quilt_loader":{"id":"fallback_api","version":"1"}}),
        );
        assert!(detect_missing_dependencies(&nested_mods, &HashMap::new()).is_empty());
    }

    #[test]
    fn quilt备选组和条件前置参与真实更新预检() {
        for depends in [
            serde_json::json!([["api_a", {"id":"alternate_api","versions":">=2"}]]),
            serde_json::json!([{"id":"primary_api","unless":{"id":"alternate_api","versions":">=2"}}]),
        ] {
            let fixture = UpdateDependencyFixture::new();
            let old = fixture.mods.join("main.jar");
            let original = dependency_jar("quilt", "main", "1", &[], &[]);
            std::fs::write(&old, &original).unwrap();
            let updated =
                serde_json::json!({"quilt_loader":{"id":"main","version":"2","depends":depends}})
                    .to_string();
            let temporary = fixture.root.join("main.tmp");
            write_descriptor_jar(&temporary, &[("quilt.mod.json", &updated)]);
            let replacements = [(old.clone(), temporary, fixture.mods.join("main-2.jar"))];
            assert!(super::validate_mod_update_dependencies(
                &fixture.root,
                "test",
                "quilt",
                "1.20.1",
                &replacements,
                &Default::default(),
            )
            .is_err());
            std::fs::write(
                fixture.mods.join("alternate.jar"),
                dependency_jar("quilt", "alternate_api", "1", &[], &[]),
            )
            .unwrap();
            assert!(super::validate_mod_update_dependencies(
                &fixture.root,
                "test",
                "quilt",
                "1.20.1",
                &replacements,
                &Default::default(),
            )
            .is_err());
            std::fs::write(
                fixture.mods.join("alternate.jar"),
                dependency_jar("quilt", "alternate_api", "2", &[], &[]),
            )
            .unwrap();
            super::validate_mod_update_dependencies(
                &fixture.root,
                "test",
                "quilt",
                "1.20.1",
                &replacements,
                &Default::default(),
            )
            .unwrap();
            assert_eq!(std::fs::read(old).unwrap(), original);
        }
    }

    #[test]
    fn 内嵌必需依赖参与分析及更新预检且外层文件保持不变() {
        for loader in ["fabric", "quilt", "forge", "neoforge"] {
            let fixture = UpdateDependencyFixture::new();
            let old = fixture.mods.join("main.jar");
            let original = dependency_jar(loader, "main", "1", &[], &[]);
            std::fs::write(&old, &original).unwrap();
            let range = if matches!(loader, "forge" | "neoforge") {
                "[2,)"
            } else {
                ">=2"
            };
            let inner = dependency_jar(loader, "inner", "1", &[("external_api", range)], &[]);
            let updated = dependency_jar(
                loader,
                "main",
                "2",
                &[("inner", "*")],
                &[("META-INF/jars/inner.jar", inner)],
            );
            let updated = if matches!(loader, "forge" | "neoforge") {
                declare_fixture_jars(updated, &[("META-INF/jars/inner.jar", "inner", "1")])
            } else {
                updated
            };
            let temporary = fixture.root.join("main.tmp");
            std::fs::write(&temporary, &updated).unwrap();
            let replacement = (old.clone(), temporary, fixture.mods.join("main-2.jar"));
            let error = super::validate_mod_update_dependencies(
                &fixture.root,
                "test",
                loader,
                "1.20.1",
                std::slice::from_ref(&replacement),
                &Default::default(),
            )
            .unwrap_err();
            assert!(
                error.contains("inner 需要 external_api"),
                "{loader}: {error}"
            );
            assert_eq!(std::fs::read(&old).unwrap(), original);
            assert!(!replacement.2.exists());
            let mut archive = zip::ZipArchive::new(Cursor::new(updated)).unwrap();
            let parsed = super::parse_zip_archive(
                &mut archive,
                "mods/main.jar",
                loader,
                &mut ModArchiveBudget::default(),
            )
            .unwrap();
            let issues = detect_missing_dependencies(
                &select_active_metadata(&parsed, loader),
                &HashMap::new(),
            );
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].file, "mods/main.jar");
            assert_eq!(issues[0].mod_id, "inner");
            assert_eq!(issues[0].dependency_id, "external_api");
            std::fs::write(
                fixture.mods.join("external.jar"),
                dependency_jar(loader, "external_api", "2", &[], &[]),
            )
            .unwrap();
            super::validate_mod_update_dependencies(
                &fixture.root,
                "test",
                loader,
                "1.20.1",
                &[replacement],
                &Default::default(),
            )
            .unwrap();
        }
    }

    #[test]
    fn 内嵌候选回溯到兼容版本且不误报未选中版本依赖() {
        let broken = dependency_jar("fabric", "inner", "2", &[("absent", "*")], &[]);
        let valid = dependency_jar("fabric", "inner", "1", &[], &[]);
        let jar = dependency_jar(
            "fabric",
            "main",
            "1",
            &[("inner", ">=1")],
            &[
                ("META-INF/jars/new.jar", broken),
                ("META-INF/jars/old.jar", valid),
            ],
        );
        let mut archive = zip::ZipArchive::new(Cursor::new(jar)).unwrap();
        let metadata = super::parse_zip_archive(
            &mut archive,
            "mods/main.jar",
            "fabric",
            &mut ModArchiveBudget::default(),
        )
        .unwrap();
        assert!(detect_missing_dependencies(&metadata, &HashMap::new()).is_empty());
        let mut strict = metadata.clone();
        strict[0].dependencies[0].version_req = ">=2".to_string();
        let issues = detect_missing_dependencies(&strict, &HashMap::new());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].dependency_id, "absent");
        let mut root = super::parse_fabric_value(
            "mods/inner.jar",
            &serde_json::json!({
                "schemaVersion":1, "id":"inner", "version":"1", "depends":{"root_missing":"*"}
            }),
        );
        root.extend(metadata);
        let issues = detect_missing_dependencies(&root, &HashMap::new());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].dependency_id, "root_missing");
    }

    #[test]
    fn fabric多层内嵌父包依赖阻止真实更新且补齐后通过() {
        let fixture = UpdateDependencyFixture::new();
        let old = fixture.mods.join("main.jar");
        let original = dependency_jar("fabric", "main", "1", &[], &[]);
        std::fs::write(&old, &original).unwrap();
        let leaf = dependency_jar("fabric", "leaf_api", "1", &[], &[]);
        let parent = dependency_jar(
            "fabric",
            "parent_bundle",
            "1",
            &[("missing_parent_api", ">=2")],
            &[("META-INF/jars/leaf.jar", leaf)],
        );
        let grandparent = dependency_jar(
            "fabric",
            "grandparent_bundle",
            "1",
            &[],
            &[("META-INF/jars/parent.jar", parent)],
        );
        let updated = dependency_jar(
            "fabric",
            "main",
            "2",
            &[("leaf_api", ">=1")],
            &[("META-INF/jars/grandparent.jar", grandparent)],
        );
        let temporary = fixture.root.join("main.tmp");
        std::fs::write(&temporary, &updated).unwrap();
        let replacement = (old.clone(), temporary, fixture.mods.join("main-2.jar"));
        let error = super::validate_mod_update_dependencies(
            &fixture.root,
            "test",
            "fabric",
            "1.20.1",
            std::slice::from_ref(&replacement),
            &Default::default(),
        )
        .unwrap_err();
        assert!(
            error.contains("parent_bundle 需要 missing_parent_api"),
            "{error}"
        );
        assert_eq!(std::fs::read(&old).unwrap(), original);
        assert!(!replacement.2.exists());

        std::fs::write(
            fixture.mods.join("parent-api.jar"),
            dependency_jar("fabric", "missing_parent_api", "2", &[], &[]),
        )
        .unwrap();
        super::validate_mod_update_dependencies(
            &fixture.root,
            "test",
            "fabric",
            "1.20.1",
            &[replacement],
            &Default::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read(old).unwrap(), original);
    }

    #[test]
    fn fabric同一叶子可从兼容父来源选取且不启用未选兄弟() {
        let leaf = dependency_jar("fabric", "leaf_api", "1", &[], &[]);
        let broken = dependency_jar(
            "fabric",
            "bad_parent",
            "1",
            &[("missing_parent_api", "*")],
            &[("META-INF/jars/leaf.jar", leaf.clone())],
        );
        let unused = dependency_jar("fabric", "unused", "1", &[("unused_api", "*")], &[]);
        let valid = dependency_jar(
            "fabric",
            "good_parent",
            "1",
            &[],
            &[
                ("META-INF/jars/leaf.jar", leaf),
                ("META-INF/jars/unused.jar", unused),
            ],
        );
        for parents in [
            vec![("META-INF/jars/bad.jar", broken.clone())],
            vec![
                ("META-INF/jars/bad.jar", broken),
                ("META-INF/jars/good.jar", valid),
            ],
        ] {
            let has_valid_parent = parents.len() == 2;
            let jar = dependency_jar("fabric", "main", "1", &[("leaf_api", "*")], &parents);
            let mut archive = zip::ZipArchive::new(Cursor::new(jar)).unwrap();
            let parsed = super::parse_zip_archive(
                &mut archive,
                "mods/main.jar",
                "fabric",
                &mut ModArchiveBudget::default(),
            )
            .unwrap();
            let issues = detect_missing_dependencies(&parsed, &HashMap::new());
            if has_valid_parent {
                assert!(issues.is_empty());
            } else {
                assert_eq!(issues.len(), 1);
                assert_eq!(issues[0].dependency_id, "missing_parent_api");
            }
        }
    }

    #[test]
    fn fabric叶子不能借同名另一父版本生效且允许父来源回溯() {
        let leaf = dependency_jar("fabric", "leaf_api", "1", &[], &[]);
        let old_parent = dependency_jar(
            "fabric",
            "parent_bundle",
            "1",
            &[],
            &[("META-INF/jars/leaf.jar", leaf.clone())],
        );
        for shared_leaf in [false, true] {
            let new_children = if shared_leaf {
                vec![("META-INF/jars/leaf.jar", leaf.clone())]
            } else {
                Vec::new()
            };
            let new_parent = dependency_jar("fabric", "parent_bundle", "2", &[], &new_children);
            let jar = dependency_jar(
                "fabric",
                "main",
                "1",
                &[("leaf_api", "*"), ("parent_bundle", ">=2")],
                &[
                    ("META-INF/jars/parent-1.jar", old_parent.clone()),
                    ("META-INF/jars/parent-2.jar", new_parent),
                ],
            );
            let mut archive = zip::ZipArchive::new(Cursor::new(jar)).unwrap();
            let parsed = super::parse_zip_archive(
                &mut archive,
                "mods/main.jar",
                "fabric",
                &mut ModArchiveBudget::default(),
            )
            .unwrap();
            let issues = detect_missing_dependencies(&parsed, &HashMap::new());
            assert_eq!(issues.is_empty(), shared_leaf);
        }
    }

    #[test]
    fn 内嵌传递依赖与循环约束有界解析() {
        let mut main = super::parse_fabric_value(
            "mods/main.jar",
            &serde_json::json!({
                "schemaVersion":1, "id":"main","version":"1","depends":{"inner":"*"}
            }),
        )
        .remove(0);
        let mut inner = super::parse_fabric_value(
            "inner.jar",
            &serde_json::json!({
                "schemaVersion":1, "id":"inner","version":"1","depends":{"leaf":"*"}
            }),
        )
        .remove(0);
        inner.embedded_mods = super::parse_fabric_value(
            "leaf.jar",
            &serde_json::json!({
                "schemaVersion":1, "id":"leaf","version":"1","depends":{"inner":"*","external":"*"}
            }),
        );
        super::attach_embedded_metadata(&mut main, vec![inner]);
        let issues = detect_missing_dependencies(&[main], &HashMap::new());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].dependency_id, "external");
        let mut selected = super::parse_fabric_value(
            "main.jar",
            &serde_json::json!({"schemaVersion":1, "id":"main","depends":{"inner":"*"}}),
        );
        let candidates = super::parse_fabric_value(
            "inner.jar",
            &serde_json::json!({"id":"inner","version":"1"}),
        );
        let candidate_metadata = candidates.clone();
        let candidates: Vec<_> = candidates
            .into_iter()
            .enumerate()
            .map(|(index, metadata)| super::EmbeddedDependencyCandidate {
                index,
                metadata,
                parent: None,
            })
            .collect();
        let mut remaining = 0;
        assert_eq!(
            super::resolve_embedded_dependency_issues(
                &selected,
                &std::collections::HashSet::new(),
                &candidates,
                &HashMap::new(),
                &mut remaining
            )
            .len(),
            1
        );
        selected.extend(candidate_metadata);
        assert!(super::resolve_embedded_dependency_issues(
            &selected,
            &std::collections::HashSet::new(),
            &candidates,
            &HashMap::new(),
            &mut remaining
        )
        .is_empty());
    }

    #[test]
    fn quilt复合版本约束保留嵌套逻辑并阻止不兼容更新() {
        assert!(version_matches_requirement("1.0", "[1.0]"));
        assert!(!version_matches_requirement("2.0", "[1.0]"));
        let versions = serde_json::json!({"all":[">=2",{"any":["<3",">=4"]}]});
        let metadata = serde_json::json!({"quilt_loader":{
            "id":"main","version":"2","depends":[{"id":"api","versions":versions}]
        }});
        let parsed = parse_quilt_value("mods/main.jar", &metadata);
        let requirement = &parsed[0].dependencies[0].version_req;
        for (actual, accepted) in [("1", false), ("2", true), ("3", false), ("4", true)] {
            assert_eq!(version_matches_requirement(actual, requirement), accepted);
        }
        assert!(!version_matches_requirement("1", r#"{"invalid":[">=2"]}"#));
        assert!(version_matches_requirement(
            "3",
            r#"{"any":[{"all":[">=3","<4"]},"1"]}"#
        ));
        let fixture = UpdateDependencyFixture::new();
        let old = fixture.mods.join("main.jar");
        std::fs::write(&old, dependency_jar("quilt", "main", "1", &[], &[])).unwrap();
        std::fs::write(
            fixture.mods.join("api.jar"),
            dependency_jar("quilt", "api", "1", &[], &[]),
        )
        .unwrap();
        let temporary = fixture.root.join("main.tmp");
        write_descriptor_jar(&temporary, &[("quilt.mod.json", &metadata.to_string())]);
        let replacements = [(old, temporary, fixture.mods.join("main-2.jar"))];
        assert!(super::validate_mod_update_dependencies(
            &fixture.root,
            "test",
            "quilt",
            "1.20.1",
            &replacements,
            &Default::default(),
        )
        .unwrap_err()
        .contains("api"));
        std::fs::write(
            fixture.mods.join("api.jar"),
            dependency_jar("quilt", "api", "2", &[], &[]),
        )
        .unwrap();
        super::validate_mod_update_dependencies(
            &fixture.root,
            "test",
            "quilt",
            "1.20.1",
            &replacements,
            &Default::default(),
        )
        .unwrap();
    }

    #[test]
    fn quilt服务端顶层和内嵌候选均不能提供客户端依赖() {
        let server_json = r#"{"quilt_loader":{"id":"api","version":"2","jars":["META-INF/jars/leaf.jar"]},"minecraft":{"environment":"dedicated_server"}}"#;
        let leaf = dependency_jar("quilt", "leaf", "2", &[], &[]);
        let server = metadata_zip(&[
            ("quilt.mod.json", server_json.as_bytes()),
            (
                "fabric.mod.json",
                br#"{"id":"fabric_fallback","version":"2"}"#,
            ),
            ("META-INF/jars/leaf.jar", &leaf),
        ]);
        let fixture = UpdateDependencyFixture::new();
        std::fs::write(fixture.mods.join("server.jar"), &server).unwrap();
        let carrier = dependency_jar(
            "quilt",
            "carrier",
            "1",
            &[],
            &[("META-INF/jars/server.jar", server)],
        );
        std::fs::write(fixture.mods.join("carrier.jar"), carrier).unwrap();
        let installed = super::InstalledModMetadata::load(&fixture.mods, "quilt");
        let (ids, _) = installed.active_ids("quilt");
        for id in ["api", "leaf", "fabric_fallback"] {
            assert!(!ids.contains(id), "{id}");
        }
        let old = fixture.mods.join("main.jar");
        std::fs::write(&old, dependency_jar("quilt", "main", "1", &[], &[])).unwrap();
        let temporary = fixture.root.join("main.tmp");
        std::fs::write(
            &temporary,
            dependency_jar("quilt", "main", "2", &[("api", ">=2")], &[]),
        )
        .unwrap();
        assert!(super::validate_mod_update_dependencies(
            &fixture.root,
            "test",
            "quilt",
            "1.20.1",
            &[(old, temporary, fixture.mods.join("main-2.jar"))],
            &Default::default(),
        )
        .unwrap_err()
        .contains("api"));
        assert!(super::embedded_jar_paths(
            &serde_json::json!({"quilt_loader":{}, "jars":[{"file":"wrong.jar"}]})
        )
        .is_empty());
    }

    fn embedded_chain(loader: &str, depth: usize) -> Vec<u8> {
        let descriptor = match loader {
            "fabric" => "fabric.mod.json",
            "quilt" => "quilt.mod.json",
            "forge" => "META-INF/mods.toml",
            _ => "META-INF/neoforge.mods.toml",
        };
        let nested = (depth > 0).then(|| embedded_chain(loader, depth - 1));
        let id = if depth == 0 {
            "leaf".to_string()
        } else {
            format!("node_{}", depth)
        };
        let mut json = match loader {
            "fabric" => serde_json::json!({"schemaVersion": 1, "id": id, "version": "2.0"}),
            _ => serde_json::json!({"quilt_loader": {"id": id, "version": "2.0"}}),
        };
        if nested.is_some() {
            if loader == "quilt" {
                json["quilt_loader"]["jars"] = serde_json::json!(["META-INF/jars/nested.jar"]);
            } else {
                json["jars"] = serde_json::json!([{"file": "META-INF/jars/nested.jar"}]);
            }
        }
        let text = if matches!(loader, "fabric" | "quilt") {
            json.to_string()
        } else {
            format!("[[mods]]\nmodId='{}'\nversion='2.0'", id)
        };
        let mut entries = vec![(descriptor, text.as_bytes())];
        if let Some(nested) = nested.as_ref() {
            entries.push(("META-INF/jars/nested.jar", nested.as_slice()));
        }
        let bytes = metadata_zip(&entries);
        if matches!(loader, "forge" | "neoforge") && depth > 0 {
            let child = if depth == 1 {
                "leaf".to_string()
            } else {
                format!("node_{}", depth - 1)
            };
            declare_fixture_jars(bytes, &[("META-INF/jars/nested.jar", &child, "2.0")])
        } else {
            bytes
        }
    }

    #[test]
    fn forge_manifest真实版本限制更新且只读取主属性() {
        for (loader, descriptor) in [
            ("forge", "META-INF/mods.toml"),
            ("neoforge", "META-INF/neoforge.mods.toml"),
        ] {
            let fixture = UpdateDependencyFixture::new();
            let old = fixture.mods.join("main.jar");
            write_descriptor_jar(&old, &[(descriptor, "[[mods]]\nmodId='main'\nversion='1'")]);
            let old_bytes = std::fs::read(&old).unwrap();
            let provider = fixture.mods.join("library.jar");
            let temporary = fixture.root.join("main-new.tmp");
            write_descriptor_jar(&temporary, &[(descriptor, "[[mods]]\nmodId='main'\nversion='2'\n[[dependencies.main]]\nmodId='library'\nmandatory=true\nversionRange='[2.0,)'")]);
            let target = fixture.mods.join("main-2.jar");
            let replacements = [(old.clone(), temporary, target.clone())];
            for (manifest_version, accepted) in [("1.\r\n 0", false), ("2.\r\n 0", true)] {
                let manifest = format!("Manifest-Version: 1.0\r\nimplementation-version: {}\r\n\r\nName: ignored.class\r\nImplementation-Version: 9.0\r\n", manifest_version);
                write_descriptor_jar(
                    &provider,
                    &[
                        (
                            descriptor,
                            "[[mods]]\nmodId='library'\nversion='${file.jarVersion}'",
                        ),
                        ("META-INF/MANIFEST.MF", &manifest),
                    ],
                );
                let result = super::validate_mod_update_dependencies(
                    &fixture.root,
                    "test",
                    loader,
                    "1.20.1",
                    &replacements,
                    &Default::default(),
                );
                if accepted {
                    result.unwrap();
                } else {
                    assert!(result.unwrap_err().contains("library [2.0,)"));
                }
                assert_eq!(std::fs::read(&old).unwrap(), old_bytes);
                assert!(!target.exists());
            }
        }
    }

    #[test]
    fn forge文件属性支持组合且未知或循环版本不能满足明确约束() {
        let parsed = super::parse_forge_mods_toml_with_manifest(
            "mod.jar",
            "[properties]\nrelease='${file.jarVersion}'\ncycle='${file.cycle}'\n[[mods]]\nmodId='resolved'\nversion='${file.release}-release'\n[[mods]]\nmodId='unknown'\nversion='${file.missing}'\n[[mods]]\nmodId='cycle'\nversion='${file.cycle}'",
            "forge", Some("1.0"),
        ).unwrap();
        assert_eq!(parsed[0].version, "1.0-release");
        assert!(version_matches_requirement(&parsed[0].version, "[1.0]"));
        for item in &parsed {
            assert!(!version_matches_requirement(&item.version, "[2.0,)"));
        }
        assert!(!super::versions_satisfy_requirement(&[], "[2.0,)"));
        assert!(!version_matches_requirement("", ">=2"));
        assert!(version_matches_requirement("${file.jarVersion}", "*"));
        assert!(!version_matches_requirement("2.0", "${file.required}"));
    }

    #[test]
    fn 多层内嵌提供者可以满足整批更新依赖() {
        for loader in ["fabric", "quilt", "forge", "neoforge"] {
            let fixture = UpdateDependencyFixture::new();
            std::fs::write(fixture.mods.join("carrier.jar"), embedded_chain(loader, 2)).unwrap();
            let descriptor = match loader {
                "fabric" => "fabric.mod.json",
                "quilt" => "quilt.mod.json",
                "forge" => "META-INF/mods.toml",
                _ => "META-INF/neoforge.mods.toml",
            };
            let (before, after) = match loader {
                "fabric" => (r#"{"id":"main","version":"1"}"#, r#"{"schemaVersion":1,"id":"main","version":"2","depends":{"leaf":">=2"}}"#),
                "quilt" => (r#"{"quilt_loader":{"id":"main","version":"1"}}"#, r#"{"quilt_loader":{"id":"main","version":"2","depends":[{"id":"leaf","versions":">=2"}]}}"#),
                _ => ("[[mods]]\nmodId='main'\nversion='1'", "[[mods]]\nmodId='main'\nversion='2'\n[[dependencies.main]]\nmodId='leaf'\nmandatory=true\nversionRange='[2,)'")
            };
            let old = fixture.mods.join("main.jar");
            let temporary = fixture.root.join("main.tmp");
            write_descriptor_jar(&old, &[(descriptor, before)]);
            write_descriptor_jar(&temporary, &[(descriptor, after)]);
            super::validate_mod_update_dependencies(
                &fixture.root,
                "test",
                loader,
                "1.20.1",
                &[(old, temporary, fixture.mods.join("main-2.jar"))],
                &Default::default(),
            )
            .unwrap();
        }
    }

    #[test]
    fn 多层解析在深度或累计预算超限时报告错误() {
        for loader in ["fabric", "forge"] {
            for (depth, limit, error_text) in [
                (super::MAX_EMBEDDED_JAR_DEPTH, 256, None),
                (
                    super::MAX_EMBEDDED_JAR_DEPTH + 1,
                    256,
                    Some("内嵌 JAR 层级超过检测限制"),
                ),
                (2, 1, Some("内嵌 JAR 累计数量超过检测限制")),
            ] {
                let mut archive =
                    zip::ZipArchive::new(Cursor::new(embedded_chain(loader, depth))).unwrap();
                let mut budget = ModArchiveBudget::new(100, 16 * 1024 * 1024, limit);
                super::validate_mod_archive(&mut archive, &mut budget).unwrap();
                let result =
                    super::parse_zip_archive(&mut archive, "carrier.jar", loader, &mut budget);
                if let Some(error_text) = error_text {
                    assert!(result.unwrap_err().contains(error_text));
                } else {
                    assert!(collect_provided_mod_versions(&result.unwrap()).contains_key("leaf"));
                }
            }
        }
    }

    #[test]
    fn 多层解析不穿过服务端父包或备用描述符() {
        let leaf = embedded_chain("fabric", 0);
        let middle = metadata_zip(&[
            ("fabric.mod.json", br#"{"schemaVersion":1, "id":"middle","version":"1","environment":"server","jars":[{"file":"META-INF/jars/leaf.jar"}]}"#),
            ("quilt.mod.json", br#"{"quilt_loader":{"id":"quilt_middle","version":"1"}}"#),
            ("META-INF/jars/leaf.jar", &leaf),
        ]);
        let outer = metadata_zip(&[
            (
                "fabric.mod.json",
                br#"{"schemaVersion":1, "id":"outer","version":"1","jars":[{"file":"META-INF/jars/middle.jar"}]}"#,
            ),
            ("META-INF/jars/middle.jar", &middle),
        ]);
        for loader in ["fabric", "quilt"] {
            let mut archive = zip::ZipArchive::new(Cursor::new(&outer)).unwrap();
            let metadata = super::parse_zip_archive(
                &mut archive,
                "outer.jar",
                loader,
                &mut ModArchiveBudget::default(),
            )
            .unwrap();
            let provided =
                collect_provided_mod_versions(&select_active_metadata(&metadata, loader));
            assert!(!provided.contains_key("leaf"));
            assert!(!provided.contains_key("middle"));
            assert_eq!(provided.contains_key("quilt_middle"), loader == "quilt");
        }
    }

    #[test]
    fn 更新新增必需前置必须由最终集合满足且校验不改文件() {
        let fixture = UpdateDependencyFixture::new();
        let old = fixture.installed("main.jar", r#"{"id":"main","version":"1"}"#);
        fixture.installed("library.jar", r#"{"id":"library","version":"1"}"#);
        let old_bytes = std::fs::read(&old).unwrap();
        let main = fixture.replacement(
            "main.jar",
            "main-2.jar",
            r#"{"schemaVersion":1, "id":"main","version":"2","depends":{"library":">=2"}}"#,
        );
        let error = fixture.validate(std::slice::from_ref(&main)).unwrap_err();
        assert!(error.contains("library >=2"));
        assert_eq!(std::fs::read(old).unwrap(), old_bytes);
        assert!(!fixture.mods.join("main-2.jar").exists());
        let library = fixture.replacement(
            "library.jar",
            "library-2.jar",
            r#"{"id":"library","version":"2"}"#,
        );
        fixture.validate(&[main, library]).unwrap();
    }

    #[test]
    fn 更新保留已有缺失但拒绝更改后的未满足约束() {
        let fixture = UpdateDependencyFixture::new();
        fixture.installed(
            "unrelated.jar",
            r#"{"schemaVersion":1, "id":"unrelated","version":"1","depends":{"absent":"*"}}"#,
        );
        fixture.installed(
            "main.jar",
            r#"{"schemaVersion":1, "id":"main","version":"1","depends":{"library":">=1"}}"#,
        );
        let unchanged = fixture.replacement(
            "main.jar",
            "renamed.jar",
            r#"{"schemaVersion":1, "id":"main","version":"2","depends":{"library":">=1"}}"#,
        );
        fixture.validate(&[unchanged]).unwrap();
        let stricter = fixture.replacement(
            "main.jar",
            "renamed.jar",
            r#"{"schemaVersion":1, "id":"main","version":"2","depends":{"library":">=2"}}"#,
        );
        assert!(fixture
            .validate(&[stricter])
            .unwrap_err()
            .contains("library >=2"));
    }

    #[test]
    fn 更新前置也检查未更新消费者的版本要求() {
        let fixture = UpdateDependencyFixture::new();
        fixture.installed(
            "consumer.jar",
            r#"{"schemaVersion":1, "id":"consumer","version":"1","depends":{"library":"<3"}}"#,
        );
        fixture.installed("library.jar", r#"{"id":"library","version":"2"}"#);
        let library = fixture.replacement(
            "library.jar",
            "library-3.jar",
            r#"{"id":"library","version":"3"}"#,
        );
        let error = fixture.validate(&[library]).unwrap_err();
        assert!(error.contains("consumer 需要 library <3"));
    }

    #[test]
    fn 更新依赖集合不包含禁用文件和服务端提供者() {
        let fixture = UpdateDependencyFixture::new();
        fixture.installed("main.jar", r#"{"id":"main","version":"1"}"#);
        fixture.installed(
            "consumer.jar.disabled",
            r#"{"schemaVersion":1, "id":"consumer","depends":{"main":"<2"}}"#,
        );
        fixture.installed("library.jar.disabled", r#"{"id":"library","version":"2"}"#);
        fixture.installed(
            "server.jar",
            r#"{"schemaVersion":1, "id":"server","environment":"server","provides":["library"]}"#,
        );
        let main = fixture.replacement(
            "main.jar",
            "main-2.jar",
            r#"{"schemaVersion":1, "id":"main","version":"2","depends":{"library":"*"}}"#,
        );
        assert!(fixture.validate(&[main]).unwrap_err().contains("library"));
        let main = fixture.replacement("main.jar", "main-2.jar", r#"{"id":"main","version":"2"}"#);
        let disabled = fixture.replacement(
            "consumer.jar.disabled",
            "consumer-2.jar.disabled",
            r#"{"schemaVersion":1, "id":"consumer","depends":{"absent":"*"}}"#,
        );
        fixture.validate(&[main, disabled]).unwrap();
    }

    #[test]
    fn 更新依赖校验不吞掉旧文件或临时文件解析错误() {
        let fixture = UpdateDependencyFixture::new();
        let old = fixture.installed("main.jar", r#"{"id":"main","version":"1"}"#);
        let main = fixture.replacement("main.jar", "main-2.jar", r#"{"id":"main","version":"2"}"#);
        std::fs::write(&main.1, b"broken").unwrap();
        assert!(fixture
            .validate(std::slice::from_ref(&main))
            .unwrap_err()
            .contains("读取 Jar 失败"));
        write_descriptor_jar(
            &main.1,
            &[("fabric.mod.json", r#"{"id":"main","version":"2"}"#)],
        );
        std::fs::write(old, b"broken").unwrap();
        assert!(fixture
            .validate(&[main])
            .unwrap_err()
            .contains("读取 Jar 失败"));
    }

    #[test]
    fn 服务端_fabric_描述符不进入客户端依赖身份和重复检测() {
        let fixture = UpdateDependencyFixture::new();
        fixture.installed(
            "client.jar",
            r#"{"schemaVersion":1, "id":"shared","environment":"client","version":"1"}"#,
        );
        fixture.installed("server.jar", r#"{"schemaVersion":1, "id":"shared","environment":"server","provides":["server_alias"],"depends":{"missing_server":"*"}}"#);
        fixture.installed(
            "server_array.jar",
            r#"{"schemaVersion":1, "id":"server_array","environment":["server"]}"#,
        );
        fixture.installed(
            "both.jar",
            r#"{"schemaVersion":1, "id":"both","environment":["server","client"]}"#,
        );
        let metadata = super::InstalledModMetadata::load(&fixture.mods, "fabric");
        let (ids, files) = metadata.active_ids("fabric");
        assert!(ids.contains("shared") && ids.contains("both"));
        assert!(!ids.contains("server_alias") && !ids.contains("server_array"));
        assert_eq!(files.len(), 2);
        let active = metadata.active_metadata("fabric");
        assert!(super::detect_duplicates(&active).is_empty());
        assert!(detect_missing_dependencies(&active, &HashMap::new()).is_empty());
    }

    #[test]
    fn 内嵌服务端_fabric_jar不向客户端提供依赖身份() {
        let mut inner = zip::ZipWriter::new(Cursor::new(Vec::new()));
        inner
            .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        inner
            .write_all(
                br#"{"schemaVersion":1, "id":"server_library","environment":"server","provides":["server_alias"]}"#,
            )
            .unwrap();
        let inner = inner.finish().unwrap().into_inner();
        let mut outer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        outer
            .start_file(
                "META-INF/jars/server.jar",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        outer.write_all(&inner).unwrap();
        let mut archive =
            zip::ZipArchive::new(Cursor::new(outer.finish().unwrap().into_inner())).unwrap();
        let provided = collect_embedded_provided_mod_versions(
            &mut archive,
            &serde_json::json!({"schemaVersion":1,"jars":[{"file":"META-INF/jars/server.jar"}]}),
            "fabric",
            0,
            &mut ModArchiveBudget::default(),
        )
        .unwrap();
        assert!(provided.is_empty());
    }

    #[test]
    fn 在线身份扫描与单文件读取都只使用当前原生描述符() {
        let dir = dependency_fixture_dir();
        let path = dir.join("universal.jar");
        write_descriptor_jar(
            &path,
            &[
                (
                    "fabric.mod.json",
                    r#"{"schemaVersion":1, "id":"fabric_part","provides":["fabric_alias"]}"#,
                ),
                (
                    "quilt.mod.json",
                    r#"{"quilt_loader":{"id":"quilt_part","provides":["quilt_alias"]}}"#,
                ),
                ("META-INF/mods.toml", "[[mods]]\nmodId='forge_part'"),
                (
                    "META-INF/neoforge.mods.toml",
                    "[[mods]]\nmodId='neoforge_part'",
                ),
            ],
        );
        for loader in ["fabric", "quilt", "forge", "neoforge"] {
            let mut active_files = std::collections::HashSet::new();
            let scanned = super::collect_installed_mod_ids(&dir, loader, &mut active_files);
            let standalone = super::read_mod_ids_from_file(&path, loader).unwrap();
            assert_eq!(scanned, standalone, "{loader}");
            assert_eq!(active_files.len(), 1);
            assert!(active_files.contains("mods/universal.jar"));
            assert!(scanned.contains(&format!("{}_part", loader)));
            let snapshot = super::InstalledModMetadata::load(&dir, loader);
            assert_eq!(
                snapshot.active_primary_ids("universal.jar", loader),
                std::collections::HashSet::from([format!("{}_part", loader)])
            );
            for other in ["fabric", "quilt", "forge", "neoforge"] {
                if other != loader {
                    assert!(!scanned.contains(&format!("{}_part", other)));
                    assert!(!scanned.contains(&format!("{}_alias", other)));
                }
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 在线身份扫描按目录识别_connector_且禁用后不保留_fabric_身份() {
        for loader in ["forge", "neoforge"] {
            let dir = dependency_fixture_dir();
            let fabric_path = dir.join("fabric.jar");
            write_descriptor_jar(
                &fabric_path,
                &[(
                    "fabric.mod.json",
                    r#"{"schemaVersion":1, "id":"fabric_library","provides":["library_alias"]}"#,
                )],
            );
            let descriptor = if loader == "forge" {
                "META-INF/mods.toml"
            } else {
                "META-INF/neoforge.mods.toml"
            };
            write_descriptor_jar(
                &dir.join("native.jar"),
                &[
                    ("fabric.mod.json", r#"{"id":"inactive_fabric_part"}"#),
                    (descriptor, "[[mods]]\nmodId='native_part'"),
                ],
            );
            let mut active_files = std::collections::HashSet::new();
            let before = super::collect_installed_mod_ids(&dir, loader, &mut active_files);
            assert_eq!(
                before,
                std::collections::HashSet::from(["native_part".to_string()])
            );
            assert!(!active_files.contains("mods/fabric.jar"));
            assert!(super::read_mod_ids_from_file(&fabric_path, loader)
                .unwrap()
                .is_empty());

            let connector_path = dir.join("connector.jar");
            write_descriptor_jar(
                &connector_path,
                &[(descriptor, "[[mods]]\nmodId='connectormod'")],
            );
            let after = super::collect_installed_mod_ids(&dir, loader, &mut active_files);
            assert!(after.contains("fabric_library"));
            assert!(after.contains("library_alias"));
            assert!(after.contains("native_part"));
            assert!(!after.contains("inactive_fabric_part"));
            assert!(active_files.contains("mods/fabric.jar"));
            let snapshot = super::InstalledModMetadata::load(&dir, loader);
            assert_eq!(
                snapshot.active_primary_ids("fabric.jar", loader),
                std::collections::HashSet::from(["fabric_library".to_string()])
            );

            std::fs::rename(&connector_path, dir.join("connector.jar.disabled")).unwrap();
            assert_eq!(
                super::collect_installed_mod_ids(&dir, loader, &mut active_files),
                before
            );
            assert!(!active_files.contains("mods/fabric.jar"));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn 在线身份增量扫描不重复读取旧包且同名替换刷新身份() {
        let dir = dependency_fixture_dir();
        let first = dir.join("first.jar");
        write_descriptor_jar(&first, &[("fabric.mod.json", r#"{"id":"old_id"}"#)]);
        let mut metadata = super::InstalledModMetadata::load(&dir, "fabric");
        metadata.archive_budget.max_archive_entries = 2;
        write_descriptor_jar(
            &dir.join("second.jar"),
            &[("fabric.mod.json", r#"{"id":"second_id"}"#)],
        );
        metadata
            .refresh(&dir, "fabric", Some("second.jar"))
            .unwrap();
        let (ids, _) = metadata.active_ids("fabric");
        assert!(ids.contains("old_id"));
        assert!(ids.contains("second_id"));
        assert!(metadata.refresh(&dir, "fabric", None).unwrap().is_empty());

        write_descriptor_jar(&first, &[("fabric.mod.json", r#"{"id":"new_id"}"#)]);
        metadata.refresh(&dir, "fabric", Some("first.jar")).unwrap();
        let (ids, _) = metadata.active_ids("fabric");
        assert!(ids.contains("new_id"));
        assert!(ids.contains("second_id"));
        assert!(!ids.contains("old_id"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 在线身份反复复用前置不重复占用三项预算() {
        let fixture = UpdateDependencyFixture::new();
        write_dependency_budget_jar(&fixture.mods.join("library.jar"), "library", 200);
        write_dependency_budget_jar(&fixture.mods.join("peer.jar"), "peer", 50);
        let mut metadata = super::InstalledModMetadata::load(&fixture.mods, "fabric");
        let before = metadata.archive_budget.usage();
        for _ in 0..8 {
            metadata
                .refresh(&fixture.mods, "fabric", Some("library.jar"))
                .unwrap();
            let after = metadata.archive_budget.usage();
            assert_eq!(after.archive_entries, before.archive_entries);
            assert_eq!(after.expanded_size, before.expanded_size);
            assert_eq!(after.embedded_jars, 250);
            let (ids, _) = metadata.active_ids("fabric");
            assert!(ids.contains("library") && ids.contains("peer"));
        }
    }

    #[test]
    fn 在线身份同批删除旧包后才计算新增包预算() {
        let fixture = UpdateDependencyFixture::new();
        let removed = fixture.mods.join("z-old.jar");
        write_dependency_budget_jar(&removed, "removed", 200);
        write_dependency_budget_jar(&fixture.mods.join("peer.jar"), "peer", 50);
        let mut metadata = super::InstalledModMetadata::load(&fixture.mods, "fabric");
        std::fs::remove_file(removed).unwrap();
        write_dependency_budget_jar(&fixture.mods.join("a-new.jar"), "new", 205);
        let changed = metadata
            .refresh(&fixture.mods, "fabric", Some("a-new.jar"))
            .unwrap();
        assert!(changed.contains("mods/z-old.jar") && changed.contains("mods/a-new.jar"));
        assert_eq!(metadata.archive_budget.embedded_jars, 255);
        let (ids, _) = metadata.active_ids("fabric");
        assert!(ids.contains("new") && ids.contains("peer") && !ids.contains("removed"));
        let fresh = super::InstalledModMetadata::load(&fixture.mods, "fabric");
        assert_eq!(
            metadata.archive_budget.archive_entries,
            fresh.archive_budget.archive_entries
        );
        assert_eq!(
            metadata.archive_budget.expanded_size,
            fresh.archive_budget.expanded_size
        );
    }

    #[test]
    fn 在线身份真实超限返回错误且不发布部分索引() {
        for limit in ["entries", "size", "embedded"] {
            let fixture = UpdateDependencyFixture::new();
            write_dependency_budget_jar(&fixture.mods.join("old.jar"), "old", 2);
            let mut metadata = super::InstalledModMetadata::load(&fixture.mods, "fabric");
            let before = metadata.archive_budget.usage();
            match limit {
                "entries" => metadata.archive_budget.max_archive_entries = before.archive_entries,
                "size" => metadata.archive_budget.max_expanded_size = before.expanded_size,
                _ => metadata.archive_budget.max_embedded_jars = before.embedded_jars,
            }
            let added = fixture.mods.join("added.jar");
            write_dependency_budget_jar(&added, "added", 1);
            let error = metadata.refresh(&fixture.mods, "fabric", None).unwrap_err();
            assert!(error.contains("超过检测限制"), "{limit}: {error}");
            assert_eq!(metadata.files.len(), 1);
            assert!(metadata.active_ids("fabric").0.contains("old"));
            assert_eq!(
                metadata.archive_budget.archive_entries,
                before.archive_entries
            );
            assert_eq!(metadata.archive_budget.expanded_size, before.expanded_size);
            assert_eq!(metadata.archive_budget.embedded_jars, before.embedded_jars);
            std::fs::remove_file(added).unwrap();
            assert!(metadata
                .refresh(&fixture.mods, "fabric", None)
                .unwrap()
                .is_empty());
        }
        let fixture = UpdateDependencyFixture::new();
        write_dependency_budget_jar(&fixture.mods.join("large.jar"), "large", 257);
        let error = super::InstalledModMetadata::load_for_game(&fixture.mods, "fabric", "1.21.1")
            .err()
            .expect("首次扫描真实超限必须返回错误");
        assert!(error.contains("内嵌 JAR 累计数量超过检测限制"));
    }

    #[test]
    fn 在线身份坏候选返回错误且已有坏包开销可释放() {
        let fixture = UpdateDependencyFixture::new();
        let original = fixture.mods.join("z-original.jar");
        write_dependency_budget_jar(&original, "original", 2);
        let malformed = fixture.mods.join("bad.jar");
        write_descriptor_jar(&malformed, &[("fabric.mod.json", "{")]);
        let mut metadata = super::InstalledModMetadata::load(&fixture.mods, "fabric");
        assert!(!metadata.active_ids("fabric").1.contains("mods/bad.jar"));
        let bad_usage = metadata.files["mods/bad.jar"].usage;
        assert!(bad_usage.archive_entries > 0 && bad_usage.expanded_size > 0);
        let before = metadata.archive_budget.usage();
        std::fs::remove_file(malformed).unwrap();
        metadata.refresh(&fixture.mods, "fabric", None).unwrap();
        assert_eq!(
            metadata.archive_budget.archive_entries,
            before.archive_entries - bad_usage.archive_entries
        );
        assert_eq!(
            metadata.archive_budget.expanded_size,
            before.expanded_size - bad_usage.expanded_size
        );
        let before_failure = metadata.archive_budget.usage();
        write_dependency_budget_jar(&fixture.mods.join("a-new.jar"), "new", 1);
        std::fs::write(original, b"not a jar").unwrap();
        let error = metadata
            .refresh(&fixture.mods, "fabric", Some("z-original.jar"))
            .unwrap_err();
        assert!(error.contains("z-original.jar"));
        assert!(metadata.active_ids("fabric").0.contains("original"));
        assert!(!metadata.active_ids("fabric").0.contains("new"));
        assert_eq!(
            metadata.archive_budget.archive_entries,
            before_failure.archive_entries
        );
        assert_eq!(
            metadata.archive_budget.expanded_size,
            before_failure.expanded_size
        );
        assert_eq!(
            metadata.archive_budget.embedded_jars,
            before_failure.embedded_jars
        );

        let absent = fixture.root.join("missing-mods");
        assert!(
            super::InstalledModMetadata::load_for_game(&absent, "fabric", "")
                .unwrap()
                .files
                .is_empty()
        );
        std::fs::write(&absent, b"not a directory").unwrap();
        assert!(super::InstalledModMetadata::load_for_game(&absent, "fabric", "").is_err());
    }

    #[test]
    fn fabric_does_not_accept_quilt_only_mods() {
        assert!(loader_is_compatible("fabric", "fabric", false));
        assert!(!loader_is_compatible("fabric", "quilt", false));
        assert!(!loader_is_compatible("fabric", "forge", false));
        assert!(!loader_is_compatible("fabric", "neoforge", false));
        assert!(loader_is_compatible("quilt", "fabric", false));
        assert!(loader_is_compatible("quilt", "quilt", false));
        assert!(!loader_is_compatible("forge", "neoforge", false));
        assert!(!loader_is_compatible("neoforge", "forge", false));
    }

    #[test]
    fn 只有实际加载器及其兼容身份能够满足依赖() {
        let fixture = UpdateDependencyFixture::new();
        let installed = HashMap::new();
        for (loader, expected) in [("fabric", true), ("quilt", true), ("vanilla", false)] {
            let runtime = super::detect_instance_runtime_versions(
                &fixture.root, "test", "1.20.1", loader, None,
            );
            assert_eq!(dependency_is_satisfied("fabricloader", "*", &installed, &runtime), expected);
            assert_eq!(dependency_is_satisfied("quilt_loader", "*", &installed, &runtime), loader == "quilt");
            assert!(!dependency_is_satisfied("fabric-api", "*", &installed, &runtime));
            assert!(!dependency_is_satisfied("qsl", "*", &installed, &runtime));
        }
    }

    #[test]
    fn connector_只有启用时提供_fabric_loader_身份() {
        let consumer = descriptor_fixture("consumer.jar", "forge", "consumer", "fabricloader");
        let connector = descriptor_fixture("connector.jar", "forge", "connector", "");
        let missing = select_active_metadata(std::slice::from_ref(&consumer), "forge");
        assert_eq!(detect_missing_dependencies(&missing, &HashMap::new()).len(), 1);
        let available = select_active_metadata(&[consumer, connector], "forge");
        assert!(detect_missing_dependencies(&available, &HashMap::new()).is_empty());
    }

    #[test]
    fn connector_only_accepts_fabric_mods() {
        assert!(loader_is_compatible("neoforge", "fabric", true));
        assert!(!loader_is_compatible("neoforge", "quilt", true));
        assert!(loader_is_compatible("forge", "fabric", true));
        assert!(!loader_is_compatible("forge", "quilt", true));
    }

    #[test]
    fn dual_descriptor_jar_uses_any_compatible_loader() {
        let metadata = |loader: &str| ModMetadata {
            file: "mods/dual.jar".to_string(),
            mod_id: format!("dual-{}", loader),
            name: "双描述符 Mod".to_string(),
            version: "1.0.0".to_string(),
            loader: loader.to_string(),
            server_only: false,
            provides: Vec::new(),
            provided_versions: HashMap::new(),
            embedded_mods: Vec::new(),
            jarjar: None,
            rules: Default::default(),
            dependencies: Vec::new(),
        };
        let mods = vec![metadata("fabric"), metadata("quilt")];
        assert!(detect_loader_mismatches(&mods, "fabric").is_empty());
        assert!(detect_loader_mismatches(&mods, "quilt").is_empty());
    }

    fn descriptor_fixture(file: &str, loader: &str, id: &str, dependency: &str) -> ModMetadata {
        ModMetadata {
            file: file.to_string(),
            mod_id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            loader: loader.to_string(),
            server_only: false,
            provides: vec![format!("{}-alias", id)],
            provided_versions: HashMap::new(),
            embedded_mods: Vec::new(),
            jarjar: None,
            rules: Default::default(),
            dependencies: if dependency.is_empty() {
                Vec::new()
            } else {
                vec![DependencyRequirement {
                    mod_id: dependency.to_string(),
                    version_req: "*".to_string(),
                    required: true,
                    alternatives: None,
                    unless: None,
                }]
            },
        }
    }

    #[test]
    fn 通用_jar_只检测当前描述符依赖且不会使用其他_loader_的提供者() {
        let mods = vec![
            descriptor_fixture("dual.jar", "fabric", "fabric_part", "fabric_dependency"),
            descriptor_fixture("dual.jar", "forge", "forge_part", "forge_dependency"),
            descriptor_fixture("library.jar", "fabric", "fabric_dependency", ""),
            descriptor_fixture("consumer.jar", "fabric", "consumer", "forge_part-alias"),
            descriptor_fixture("wrong.jar", "forge", "wrong_loader", "wrong_dependency"),
        ];
        let active = select_active_metadata(&mods, "fabric");
        assert_eq!(active.len(), 3);
        let issues = detect_missing_dependencies(&active, &HashMap::new());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].dependency_id, "forge_part-alias");
        let mismatches = detect_loader_mismatches(&mods, "fabric");
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].file, "wrong.jar");
        let forge = select_active_metadata(&mods, "forge");
        assert_eq!(forge.len(), 2);
        assert!(!collect_provided_mod_versions(&forge).contains_key("fabric_part-alias"));
    }

    #[test]
    fn quilt_原生描述符优先且_fabric_单描述符仍然兼容() {
        let mods = vec![
            descriptor_fixture("dual.jar", "fabric", "fabric_part", "fabric_dependency"),
            descriptor_fixture("dual.jar", "quilt", "quilt_part", "quilt_dependency"),
            descriptor_fixture("standalone.jar", "fabric", "standalone", ""),
        ];
        let active = select_active_metadata(&mods, "quilt");
        let provided = collect_provided_mod_versions(&active);
        assert!(!provided.contains_key("fabric_part-alias"));
        assert!(provided.contains_key("quilt_part-alias"));
        assert!(provided.contains_key("standalone"));
        let issues = detect_missing_dependencies(&active, &HashMap::new());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].dependency_id, "quilt_dependency");
    }

    #[test]
    fn connector_只由当前原生描述符启用且不会覆盖通用包原生描述符() {
        for loader in ["forge", "neoforge"] {
            let mut mods = vec![
                descriptor_fixture("dual.jar", "fabric", "fabric_part", ""),
                descriptor_fixture("dual.jar", loader, "native_part", ""),
                descriptor_fixture("standalone.jar", "fabric", "standalone", ""),
                descriptor_fixture("connector.jar", "quilt", "connector", ""),
            ];
            assert_eq!(select_active_metadata(&mods, loader).len(), 1);
            assert!(detect_loader_mismatches(&mods, loader)
                .iter()
                .any(|issue| issue.file == "standalone.jar"));
            mods[3].loader = loader.to_string();
            let provided = collect_provided_mod_versions(&select_active_metadata(&mods, loader));
            assert!(provided.contains_key("standalone"));
            assert!(provided.contains_key("native_part"));
            assert!(!provided.contains_key("fabric_part"));
            assert!(detect_loader_mismatches(&mods, loader).is_empty());
        }
    }

    #[test]
    fn legacy_neoforge_描述符优先级与_connector_保持单向兼容() {
        let legacy = super::analysis_loader_context("neoforge", "1.20.1");
        let mut mods = vec![
            descriptor_fixture("dual.jar", "fabric", "fabric_part", ""),
            descriptor_fixture("dual.jar", "neoforge", "neo_part", ""),
            descriptor_fixture("dual.jar", "forge", "forge_part", ""),
            descriptor_fixture("connector.jar", "forge", "connector", ""),
            descriptor_fixture("standalone.jar", "fabric", "standalone", ""),
        ];
        let ids = collect_provided_mod_versions(&select_active_metadata(&mods, legacy));
        assert!(ids.contains_key("forge_part"));
        assert!(ids.contains_key("standalone"));
        assert!(!ids.contains_key("neo_part"));
        assert!(!ids.contains_key("fabric_part"));
        assert!(detect_loader_mismatches(&mods, legacy).is_empty());
        mods[2].server_only = true;
        assert!(!select_active_metadata(&mods, legacy)
            .iter()
            .any(|item| item.file == "dual.jar"));
        assert!(!loader_is_compatible(
            super::analysis_loader_context("neoforge", "1.20.2"),
            "forge",
            false
        ));
        assert!(!loader_is_compatible("forge", "neoforge", false));
    }

    #[test]
    fn legacy_neoforge_内嵌forge身份随上下文重建旧缓存() {
        let fixture = UpdateDependencyFixture::new();
        let nested = metadata_zip(&[(
            "META-INF/mods.toml",
            b"[[mods]]\nmodId='embedded_forge'\nversion='1'",
        )]);
        let bytes = metadata_zip(&[
            (
                "META-INF/neoforge.mods.toml",
                b"[[mods]]\nmodId='carrier'\nversion='1'",
            ),
            ("META-INF/jars/embedded.jar", &nested),
        ]);
        let bytes = declare_fixture_jars(
            bytes,
            &[("META-INF/jars/embedded.jar", "embedded_forge", "1")],
        );
        let path = fixture.mods.join("carrier.jar");
        std::fs::write(&path, bytes).unwrap();
        let mut cache = super::ModMetaCache::default();
        let mut changed = false;
        let parsed = super::read_mod_metadata_with_cache(
            &path,
            "mods/carrier.jar",
            "neoforge",
            &mut cache,
            &mut changed,
            &mut ModArchiveBudget::default(),
        )
        .unwrap();
        assert!(!collect_provided_mod_versions(&parsed).contains_key("embedded_forge"));
        let legacy = super::analysis_loader_context("neoforge", "1.20.1");
        changed = false;
        let parsed = super::read_mod_metadata_with_cache(
            &path,
            "mods/carrier.jar",
            legacy,
            &mut cache,
            &mut changed,
            &mut ModArchiveBudget::default(),
        )
        .unwrap();
        assert!(changed);
        assert!(
            collect_provided_mod_versions(&select_active_metadata(&parsed, legacy))
                .contains_key("embedded_forge")
        );
        assert_eq!(cache.files["mods/carrier.jar"].loader, legacy);
    }

    #[test]
    fn legacy_neoforge_完整坐标与真实语言版本阻止不兼容事务() {
        let fixture = UpdateDependencyFixture::new();
        fixture.version_json(
            "test",
            &serde_json::json!({
                "loader": {"type":"neoforge", "version":"1.20.1-47.1.106"},
                "libraries": [{"name":"net.neoforged:fmlloader:1.20.1-47.1.106"}]
            }),
        );
        fixture.library_jar(
            "net.neoforged:forge:1.20.1-47.1.106:client",
            &[
                (
                    "META-INF/MANIFEST.MF",
                    "Manifest-Version: 1.0\nImplementation-Version: 47.1.106\n\n",
                ),
                (
                    "net/minecraftforge/fml/javafmlmod/FMLJavaModLanguageProvider.class",
                    "",
                ),
            ],
        );
        write_descriptor_jar(
            &fixture.mods.join("language.jar"),
            &[(
                "META-INF/services/net.minecraftforge.forgespi.language.IModLanguageProvider",
                "test.Provider",
            )],
        );
        let runtime = super::detect_instance_runtime_versions(
            &fixture.root,
            "test",
            "1.20.1",
            "neoforge",
            None,
        );
        for id in ["forge", "fml", "javafml"] {
            assert_eq!(runtime[id], vec!["47.1.106"]);
        }
        assert!(!runtime.contains_key("neoforge"));
        for (required, allowed) in [("[47,)", true), ("[48,)", false)] {
            let descriptor = format!("modLoader='javafml'\nloaderVersion='{required}'\n[[mods]]\nmodId='legacy_mod'\nversion='1'\n[[dependencies.legacy_mod]]\nmodId='forge'\nmandatory=true\nversionRange='{required}'");
            let path = fixture.mods.join("legacy.jar");
            write_descriptor_jar(&path, &[("META-INF/mods.toml", &descriptor)]);
            let installed =
                super::InstalledModMetadata::load_for_game(&fixture.mods, "neoforge", "1.20.1")
                    .unwrap();
            assert!(installed.active_ids("neoforge").0.contains("legacy_mod"));
            assert!(installed
                .active_primary_ids("legacy.jar", "neoforge")
                .contains("legacy_mod"));
            let result = super::validate_mod_download_dependencies(
                &fixture.root,
                "test",
                "neoforge",
                "1.20.1",
                std::slice::from_ref(&path),
                &[],
                &Default::default(),
            );
            assert_eq!(result.is_ok(), allowed, "{required}: {result:?}");
        }
        let old = fixture.mods.join("legacy.jar");
        write_descriptor_jar(
            &old,
            &[(
                "META-INF/mods.toml",
                "[[mods]]\nmodId='legacy_mod'\nversion='1'",
            )],
        );
        let candidate = fixture.root.join("candidate.jar");
        write_descriptor_jar(&candidate, &[("META-INF/mods.toml", "modLoader='javafml'\nloaderVersion='[48,)'\n[[mods]]\nmodId='legacy_mod'\nversion='2'")]);
        let replacements = [(old.clone(), candidate, old)];
        assert!(super::validate_mod_update_dependencies(
            &fixture.root,
            "test",
            "neoforge",
            "1.20.1",
            &replacements,
            &Default::default(),
        )
        .unwrap_err()
        .contains("javafml"));
    }

    #[test]
    fn fabric_v0_读取旧依赖与运行端且不会提供新版别名() {
        let mut mods = super::parse_fabric_value(
            "main.jar",
            &serde_json::json!({
                "id": "main", "version": "1", "requires": {"api": ">=2"},
                "conflicts": {"rival": "<2"}, "depends": {"ignored": "*"},
                "provides": ["unused_alias"]
            }),
        );
        assert_eq!(mods[0].dependencies[0].mod_id, "api");
        assert!(mods[0].provides.is_empty());
        let server = super::parse_fabric_value(
            "server.jar",
            &serde_json::json!({"schemaVersion":0, "id":"server_mod", "version":"1", "side":"server"}),
        );
        assert!(server[0].server_only);
        assert_eq!(
            detect_missing_dependencies(&mods, &HashMap::new())[0].dependency_id,
            "api"
        );
        mods.extend(super::parse_fabric_value(
            "api.jar",
            &serde_json::json!({"id":"api","version":"2"}),
        ));
        mods.extend(super::parse_fabric_value(
            "rival.jar",
            &serde_json::json!({"id":"rival","version":"1"}),
        ));
        let issues = detect_missing_dependencies(&mods, &HashMap::new());
        assert_eq!(issues.len(), 1);
        assert!(issues[0].dependency_id.contains("rival"));
    }

    #[test]
    fn fabric_主_id_不能与另一模组的别名共存() {
        let mut mods = super::parse_fabric_value(
            "provider.jar",
            &serde_json::json!({"schemaVersion":1,"id":"provider","version":"1","provides":["shared"]}),
        );
        mods.extend(super::parse_fabric_value(
            "shared.jar",
            &serde_json::json!({"schemaVersion":1,"id":"shared","version":"1"}),
        ));
        let issues = detect_missing_dependencies(&mods, &HashMap::new());
        assert_eq!(issues.len(), 2);
        assert!(issues.iter().all(|issue| issue.dependency_id == "shared"));
    }

    #[test]
    fn neoforge_软冲突只告警而硬冲突只阻止匹配范围() {
        for kind in ["incompatible", "discouraged"] {
            for (actual, overlaps) in [("1", false), ("2", true), ("3", false)] {
                let mut mods = parse_forge_mods_toml(
                    "main.jar",
                    &format!(
                        "[[mods]]\nmodId='main'\n[[dependencies.main]]\nmodId='other'\nversionRange='[2,3)'\ntype='{kind}'"
                    ),
                    "neoforge",
                )
                .unwrap();
                mods.extend(
                    parse_forge_mods_toml(
                        "other.jar",
                        &format!("[[mods]]\nmodId='other'\nversion='{actual}'"),
                        "neoforge",
                    )
                    .unwrap(),
                );
                let runtime = HashMap::new();
                assert_eq!(
                    !detect_missing_dependencies(&mods, &runtime).is_empty(),
                    overlaps && kind == "incompatible",
                );
                assert_eq!(
                    !super::discouraged_dependency_warnings(&mods, &runtime).is_empty(),
                    overlaps && kind == "discouraged",
                );
            }
        }
    }

    #[test]
    fn neoforge_manifest_只放行合法库类型() {
        let fixture = UpdateDependencyFixture::new();
        let path = fixture.mods.join("library.jar");
        for (kind, accepted) in [("GAMELIBRARY", true), ("LIBRARY", true), ("MOD", false)] {
            write_descriptor_jar(
                &path,
                &[(
                    "META-INF/MANIFEST.MF",
                    &format!("Manifest-Version: 1.0\r\nFMLModType: {kind}\r\n\r\n"),
                )],
            );
            let result = super::parse_dependency_metadata(
                &path,
                "mods/library.jar",
                "neoforge",
                &mut ModArchiveBudget::default(),
            );
            assert_eq!(result.is_ok(), accepted, "{kind}");
        }
    }

    #[test]
    fn forge_与_neoforge_必需依赖默认值及显式类型按加载器区分() {
        for (loader, declaration, required) in [
            ("forge", "mandatory=true", true),
            ("forge", "mandatory=false", false),
            ("forge", "", false),
            ("neoforge", "", true),
            ("neoforge", "type='required'", true),
            ("neoforge", "type='optional'", false),
            ("neoforge", "mandatory=false", false),
        ] {
            let parsed = parse_forge_mods_toml(
                "mods/main.jar",
                &format!(
                    "[[mods]]\nmodId='main'\n[[dependencies.main]]\nmodId='library'\n{declaration}"
                ),
                loader,
            )
            .unwrap();
            assert_eq!(
                parsed[0].dependencies[0].required, required,
                "{loader}: {declaration}"
            );
        }
    }

    #[test]
    fn forge_实际语言包段优先并按有效fmlloader阻止不兼容下载更新() {
        let fixture = UpdateDependencyFixture::new();
        fixture.version_json(
            "parent",
            &serde_json::json!({
                "libraries": [{"name": "net.minecraftforge:fmlloader:1.20.1-48.1.0"}]
            }),
        );
        fixture.version_json(
            "test",
            &serde_json::json!({
                "inheritsFrom": "parent", "loaderVersion": "49.0.0",
                "libraries": [{"name": "net.minecraftforge:fmlloader:1.20.1-47.4.0"}]
            }),
        );
        let providers = [
            "net/minecraftforge/fml/javafmlmod/FMLJavaModLanguageProvider.class",
            "net/minecraftforge/fml/lowcodemod/LowCodeModLanguageProvider.class",
        ];
        fixture.library_jar(
            "net.minecraftforge:forge:1.20.1-48.1.0:client",
            &[
                (
                    "META-INF/MANIFEST.MF",
                    "Manifest-Version: 1.0\nImplementation-Version: 48.1.0\n\n",
                ),
                (providers[0], ""),
                (providers[1], ""),
            ],
        );
        fixture.library_jar("net.minecraftforge:forge:1.20.1-47.4.0:client", &[
            ("META-INF/MANIFEST.MF",
                "Manifest-Version: 1.0\r\nImplementation-Version: 99\r\n\r\nName: net/minecraftforge/fml/javafmlmod/\r\nImplementation-Version: 47.4\r\n .0\r\n\r\nName: net/minecraftforge/fml/lowcodemod/\r\nImplementation-Version: 47.4.0\r\n\r\nName: net/minecraftforge/fml/loading/\r\nImplementation-Version: 1.0\r\n\r\n"),
            (providers[0], ""), (providers[1], ""),
        ]);
        let runtime =
            super::detect_instance_runtime_versions(&fixture.root, "test", "1.20.1", "forge", None);
        assert_eq!(runtime["javafml"], vec!["47.4.0"]);
        assert_eq!(runtime["lowcodefml"], vec!["47.4.0"]);
        for language in ["javafml", "lowcodefml"] {
            for (requirement, allowed) in [
                ("[48,)", false),
                ("[47]", false),
                ("[47,)", true),
                ("[47.1,)", true),
            ] {
                let descriptor = format!(
                    "modLoader='{language}'\nloaderVersion='{requirement}'\n[[mods]]\nmodId='main'\nversion='2'"
                );
                let current = fixture.mods.join("main.jar");
                write_descriptor_jar(&current, &[("META-INF/mods.toml", &descriptor)]);
                let downloaded = super::validate_mod_download_dependencies(
                    &fixture.root,
                    "test",
                    "forge",
                    "1.20.1",
                    std::slice::from_ref(&current),
                    &[],
                    &Default::default(),
                );
                if allowed {
                    downloaded.unwrap();
                } else {
                    assert!(
                        downloaded.unwrap_err().contains(language),
                        "{language} {requirement}"
                    );
                }
                let original = "[[mods]]\nmodId='main'\nversion='1'";
                write_descriptor_jar(&current, &[("META-INF/mods.toml", original)]);
                let original_bytes = std::fs::read(&current).unwrap();
                let temporary = fixture.root.join("main.tmp");
                write_descriptor_jar(&temporary, &[("META-INF/mods.toml", &descriptor)]);
                let replacement = (current.clone(), temporary, fixture.mods.join("main-2.jar"));
                let updated = super::validate_mod_update_dependencies(
                    &fixture.root,
                    "test",
                    "forge",
                    "1.20.1",
                    std::slice::from_ref(&replacement),
                    &Default::default(),
                );
                if allowed {
                    updated.unwrap();
                } else {
                    assert!(
                        updated.unwrap_err().contains(language),
                        "{language} {requirement}"
                    );
                }
                assert_eq!(std::fs::read(&current).unwrap(), original_bytes);
                assert!(!replacement.2.exists());
            }
        }
    }

    #[test]
    fn forge_语言版本缺包不猜且仅读取实际提供者的主段或包段() {
        let fixture = UpdateDependencyFixture::new();
        fixture.version_json(
            "test",
            &serde_json::json!({
                "loaderVersion": "47.4.0",
                "libraries": [{"name": "net.minecraftforge:javafmllanguage:1.20.1-47.4.0"}]
            }),
        );
        let detect = || {
            super::detect_instance_runtime_versions(&fixture.root, "test", "1.20.1", "forge", None)
        };
        assert!(!detect().contains_key("javafml"));
        assert!(!dependency_is_satisfied(
            "javafml",
            "[47.1,)",
            &HashMap::new(),
            &detect()
        ));
        let provider = "net/minecraftforge/fml/javafmlmod/FMLJavaModLanguageProvider.class";
        fixture.library_jar(
            "net.minecraftforge:javafmllanguage:1.20.1-47.4.0",
            &[(
                "META-INF/MANIFEST.MF",
                "Manifest-Version: 1.0\nImplementation-Version: 47.4.0\n\n",
            )],
        );
        assert!(!detect().contains_key("javafml"));
        fixture.library_jar(
            "net.minecraftforge:javafmllanguage:1.20.1-47.4.0",
            &[
                (
                    "META-INF/MANIFEST.MF",
                    "Manifest-Version: 1.0\n\nName: unrelated/\nImplementation-Version: 48\n\n",
                ),
                (provider, ""),
            ],
        );
        assert!(!detect().contains_key("javafml"));
        fixture.library_jar(
            "net.minecraftforge:javafmllanguage:1.20.1-47.4.0",
            &[
                (
                    "META-INF/MANIFEST.MF",
                    "Manifest-Version: 1.0\nImplementation-Version: 47.4.0\n\n",
                ),
                (provider, ""),
            ],
        );
        assert_eq!(detect()["javafml"], vec!["47.4.0"]);
        assert!(!detect().contains_key("lowcodefml"));
        let other_os = if std::env::consts::OS == "windows" {
            "linux"
        } else {
            "windows"
        };
        fixture.version_json(
            "test",
            &serde_json::json!({
                "loaderVersion": "47.4.0",
                "libraries": [{"name": "net.minecraftforge:javafmllanguage:1.20.1-47.4.0",
                    "rules": [{"action": "allow", "os": {"name": other_os}}]}]
            }),
        );
        assert!(!detect().contains_key("javafml"));
        fixture.version_json(
            "test",
            &serde_json::json!({
                "loaderVersion": "47.4.0",
                "libraries": [{"name": "net.minecraftforge:javafmllanguage:1.20.1-47.4.0",
                    "downloads": {"artifact": {"path": "../outside.jar"}}}]
            }),
        );
        assert!(!detect().contains_key("javafml"));
    }

    #[test]
    fn forge按mod应用java功能约束并保留补丁版本() {
        let mods = super::parse_forge_mods_toml(
            "mods/features.jar",
            r#"
[[mods]]
modId = "modern"
features = { java_version = "[21.0.2,22)" }
[[mods]]
modId = "legacy"
[[mods]]
modId = "recommended"
features = { java_version = "17" }
[features.legacy]
java_version = "[21,)"
"#,
            "forge",
        )
        .unwrap();
        assert!(mods[2].dependencies.is_empty());
        for (java, expected) in [("21.0.1", 1), ("21.0.3", 0), ("22", 1), ("17", 2)] {
            let runtime = HashMap::from([("java".to_string(), vec![java.to_string()])]);
            let issues = detect_missing_dependencies(&mods, &runtime);
            assert_eq!(issues.len(), expected, "Java {java}");
        }
    }

    #[test]
    fn 依赖分析用所选java架构解析继承库() {
        let fixture = UpdateDependencyFixture::new();
        for (name, arch, version, parent) in [
            ("base", "x86_64", "47.4.0", serde_json::Value::Null),
            ("test", "arm64", "47.4.1", serde_json::json!("base")),
        ] {
            fixture.version_json(
                name,
                &serde_json::json!({
                    "inheritsFrom": parent,
                    "libraries": [{
                        "name": format!("net.minecraftforge:forge:1.20.1-{version}"),
                        "rules": [{"action": "allow", "os": {"arch": arch}}]
                    }]
                }),
            );
        }
        for (arch, expected) in [("x86_64", "47.4.0"), ("arm64", "47.4.1")] {
            let runtime = super::detect_instance_runtime_versions_for_java(
                &fixture.root,
                "test",
                "1.20.1",
                "forge",
                Some("17.0.1"),
                Some(arch),
            );
            assert_eq!(runtime["forge"], [expected]);
        }
    }

    #[test]
    fn forge_1192仅javafml保留42兼容范围() {
        let fixture = UpdateDependencyFixture::new();
        fixture.version_json(
            "test",
            &serde_json::json!({
                "libraries": [{"name": "net.minecraftforge:forge:1.19.2-43.3.0:client"}]
            }),
        );
        fixture.library_jar(
            "net.minecraftforge:forge:1.19.2-43.3.0:client",
            &[
                (
                    "META-INF/MANIFEST.MF",
                    "Manifest-Version: 1.0\nImplementation-Version: 43.3.0\n\n",
                ),
                (
                    "net/minecraftforge/fml/javafmlmod/FMLJavaModLanguageProvider.class",
                    "",
                ),
                (
                    "net/minecraftforge/fml/lowcodemod/LowCodeModLanguageProvider.class",
                    "",
                ),
            ],
        );
        for (mc, accepts_42) in [("1.19.2", true), ("1.19.1", false)] {
            let runtime =
                super::detect_instance_runtime_versions(&fixture.root, "test", mc, "forge", None);
            assert_eq!(
                dependency_is_satisfied("javafml", "[42]", &HashMap::new(), &runtime),
                accepts_42
            );
            assert!(!dependency_is_satisfied(
                "lowcodefml",
                "[42]",
                &HashMap::new(),
                &runtime
            ));
            assert!(dependency_is_satisfied(
                "javafml",
                "[43,)",
                &HashMap::new(),
                &runtime
            ));
        }
    }

    #[test]
    fn forge_根级语言约束应用于所有mod且重建旧缓存() {
        let fixture = UpdateDependencyFixture::new();
        let path = fixture.mods.join("language.jar");
        write_descriptor_jar(
            &path,
            &[("META-INF/mods.toml",
                "modLoader='javafml'\nloaderVersion='[48,)'\n[[mods]]\nmodId='first'\nversion='1'\n[[mods]]\nmodId='second'\nversion='1'")],
        );
        let mut cache = super::ModMetaCache::default();
        let mut changed = false;
        super::read_mod_metadata_with_cache(
            &path,
            "mods/language.jar",
            "forge",
            &mut cache,
            &mut changed,
            &mut ModArchiveBudget::default(),
        )
        .unwrap();
        assert!(changed);
        cache.version = 20;
        for metadata in &mut cache.files.get_mut("mods/language.jar").unwrap().mods {
            metadata.dependencies.clear();
        }
        super::save_meta_cache(&fixture.root, "test", &cache).unwrap();
        let mut cache = super::load_meta_cache(&fixture.root, "test");
        assert_eq!(cache.version, super::META_CACHE_VERSION);
        assert!(cache.files.is_empty());
        for expected_changed in [true, false] {
            let mut changed = false;
            let metadata = super::read_mod_metadata_with_cache(
                &path,
                "mods/language.jar",
                "forge",
                &mut cache,
                &mut changed,
                &mut ModArchiveBudget::default(),
            )
            .unwrap();
            assert_eq!(changed, expected_changed);
            assert_eq!(metadata.len(), 2);
            for item in metadata {
                assert_eq!(item.dependencies.len(), 1);
                assert_eq!(item.dependencies[0].mod_id, "javafml");
                assert_eq!(item.dependencies[0].version_req, "[48,)");
                assert!(item.dependencies[0].required);
            }
            super::save_meta_cache(&fixture.root, "test", &cache).unwrap();
            cache = super::load_meta_cache(&fixture.root, "test");
        }
        for (loader, language) in [("forge", "kotlinforforge"), ("neoforge", "kotlinforforge")] {
            let parsed = parse_forge_mods_toml(
                "other.jar",
                &format!("modLoader='{language}'\nloaderVersion='[48,)'\n[[mods]]\nmodId='other'"),
                loader,
            )
            .unwrap();
            assert!(parsed[0].dependencies.is_empty(), "{loader}: {language}");
        }
    }

    #[test]
    fn neoforge_真实语言库规则同时约束分析下载和更新() {
        let java_provider = "net/neoforged/fml/javafmlmod/FMLJavaModLanguageProvider.class";
        let lowcode_provider = "net/neoforged/fml/lowcodemod/LowCodeModLanguageProvider.class";
        for (mc, neo, build, language_version, module_version, split_languages) in [
            ("1.20.2", "20.2.93", "1.0.16", "1.0", false, true),
            ("1.20.4", "20.4.237", "2.0.17", "2.0", false, false),
            ("1.20.6", "20.6.1", "3.0.1", "3.0", false, false),
            ("1.20.6", "20.6.139", "3.0.42", "3.0.42", true, false),
            ("1.21.1", "21.1.234", "4.0.45", "4.0.45", true, false),
        ] {
            let fixture = UpdateDependencyFixture::new();
            let artifacts = if split_languages {
                vec!["language-java", "language-lowcode"]
            } else {
                vec!["loader"]
            };
            let mut libraries = vec![serde_json::json!({
                "name": format!("net.neoforged:neoforge:{neo}")
            })];
            for artifact in artifacts {
                let coordinate = format!("net.neoforged.fancymodloader:{artifact}:{build}@jar");
                libraries.push(serde_json::json!({"name": coordinate}));
                let providers = match artifact {
                    "language-java" => vec![java_provider],
                    "language-lowcode" => vec![lowcode_provider],
                    _ => vec![java_provider, lowcode_provider],
                };
                let implementation = if module_version {
                    build.rsplit_once('.').unwrap().0
                } else {
                    language_version
                };
                write_fml_language_fixture(
                    &fixture,
                    &coordinate,
                    implementation,
                    (!split_languages).then_some(module_version),
                    &providers,
                );
            }
            fixture.version_json(
                "test",
                &serde_json::json!({"loaderVersion": neo, "libraries": libraries}),
            );
            let runtime = super::detect_instance_runtime_versions(
                &fixture.root,
                "test",
                mc,
                "neoforge",
                None,
            );
            assert_eq!(runtime["neoforge"], vec![neo]);
            assert!(!runtime.contains_key("fml"));
            for language in ["javafml", "lowcodefml"] {
                assert_eq!(runtime[language], vec![language_version]);
                for (required, allowed) in [
                    (format!("[{language_version}]"), true),
                    ("[5,)".to_string(), false),
                    ("[1,5)".to_string(), true),
                    (format!("[{build},)"), module_version),
                ] {
                    let descriptor = format!("modLoader='{language}'\nloaderVersion='{required}'\n[[mods]]\nmodId='main'\nversion='2'");
                    let current = fixture.mods.join("main.jar");
                    write_descriptor_jar(&current, &[("META-INF/neoforge.mods.toml", &descriptor)]);
                    let metadata = parse_fixture_jar(
                        std::fs::read(&current).unwrap(),
                        "mods/main.jar",
                        "neoforge",
                    );
                    assert_eq!(
                        detect_missing_dependencies(&metadata, &runtime).is_empty(),
                        allowed,
                        "{build}: {language} {required}"
                    );
                    let downloaded = super::validate_mod_download_dependencies(
                        &fixture.root,
                        "test",
                        "neoforge",
                        mc,
                        std::slice::from_ref(&current),
                        &[],
                        &Default::default(),
                    );
                    assert_eq!(
                        downloaded.is_ok(),
                        allowed,
                        "{build}: {language} {required}: {downloaded:?}"
                    );
                    write_descriptor_jar(
                        &current,
                        &[(
                            "META-INF/neoforge.mods.toml",
                            "[[mods]]\nmodId='main'\nversion='1'",
                        )],
                    );
                    let original = std::fs::read(&current).unwrap();
                    let temporary = fixture.root.join("main.tmp");
                    write_descriptor_jar(
                        &temporary,
                        &[("META-INF/neoforge.mods.toml", &descriptor)],
                    );
                    let target = fixture.mods.join("main-2.jar");
                    let updated = super::validate_mod_update_dependencies(
                        &fixture.root,
                        "test",
                        "neoforge",
                        mc,
                        &[(current.clone(), temporary, target.clone())],
                        &Default::default(),
                    );
                    assert_eq!(
                        updated.is_ok(),
                        allowed,
                        "{build}: {language} {required}: {updated:?}"
                    );
                    assert_eq!(std::fs::read(current).unwrap(), original);
                    assert!(!target.exists());
                }
            }
        }
    }

    fn write_fml_language_fixture(
        fixture: &UpdateDependencyFixture,
        coordinate: &str,
        implementation: &str,
        module_lookup: Option<bool>,
        providers: &[&str],
    ) {
        let manifest = format!("Manifest-Version: 1.0\r\nAutomatic-Module-Name: fml_loader\r\nImplementation-Version: {implementation}\r\nFMLModType: LIBRARY\r\n\r\n");
        let mut entries = vec![("META-INF/MANIFEST.MF", manifest.as_bytes())];
        let lookup = module_lookup.map(fml_lookup_constant_pool_fixture);
        if let Some(lookup) = lookup.as_ref() {
            entries.push((
                "net/neoforged/fml/loading/JarVersionLookupHandler.class",
                lookup,
            ));
        }
        entries.extend(providers.iter().map(|name| (*name, b"".as_slice())));
        let path = crate::instance::libraries_dir(&fixture.root)
            .join(crate::installer::maven_name_to_path(coordinate));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, metadata_zip(&entries)).unwrap();
    }

    fn fml_lookup_constant_pool_fixture(module_lookup: bool) -> Vec<u8> {
        let constants = if module_lookup {
            vec![
                "java/lang/module/ModuleDescriptor",
                "rawVersion",
                "getModule",
            ]
        } else {
            vec!["java/lang/Package", "getImplementationVersion"]
        };
        let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 61];
        bytes.extend_from_slice(&((constants.len() + 1) as u16).to_be_bytes());
        for value in constants {
            bytes.push(1);
            bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
        bytes
    }

    #[test]
    fn neoforge_语言版本按实际继承库和文件路径读取且未知时不猜() {
        let fixture = UpdateDependencyFixture::new();
        let coordinate = "net.neoforged.fancymodloader:loader:4.0.45";
        let provider = "net/neoforged/fml/javafmlmod/FMLJavaModLanguageProvider.class";
        fixture.version_json(
            "parent",
            &serde_json::json!({"libraries": [
                {"name": "net.neoforged.fancymodloader:loader:2.0.17"}
            ]}),
        );
        write_fml_language_fixture(
            &fixture,
            "net.neoforged.fancymodloader:loader:2.0.17",
            "2.0",
            Some(false),
            &[provider],
        );
        let config = serde_json::json!({"inheritsFrom": "parent", "loaderVersion": "21.1.234", "libraries": [{"name": coordinate}]});
        fixture.version_json("test", &config);
        let detect = || {
            super::detect_instance_runtime_versions(
                &fixture.root,
                "test",
                "1.21.1",
                "neoforge",
                None,
            )
        };
        assert!(!detect().contains_key("javafml"));
        write_fml_language_fixture(&fixture, coordinate, "4.0", Some(true), &[provider]);
        assert_eq!(detect()["javafml"], vec!["4.0.45"]);
        assert!(!detect().contains_key("lowcodefml"));
        for providers in [
            vec![],
            vec!["net/minecraftforge/fml/javafmlmod/FMLJavaModLanguageProvider.class"],
        ] {
            write_fml_language_fixture(&fixture, coordinate, "4.0", Some(true), &providers);
            assert!(!detect().contains_key("javafml"));
        }
        for (lookup, providers) in [
            (None, vec![provider]),
            (Some(true), vec![provider, "module-info.class"]),
        ] {
            write_fml_language_fixture(&fixture, coordinate, "4.0", lookup, &providers);
            assert!(!detect().contains_key("javafml"));
        }
        write_fml_language_fixture(&fixture, coordinate, "4.0", Some(true), &[provider]);
        let mut custom = config.clone();
        let actual = "custom/fml-4.0.40.jar";
        let actual_path = crate::instance::libraries_dir(&fixture.root).join(actual);
        std::fs::create_dir_all(actual_path.parent().unwrap()).unwrap();
        std::fs::copy(
            crate::instance::libraries_dir(&fixture.root)
                .join(crate::installer::maven_name_to_path(coordinate)),
            actual_path,
        )
        .unwrap();
        custom["libraries"][0]["downloads"] = serde_json::json!({"artifact": {"path": actual}});
        fixture.version_json("test", &custom);
        assert_eq!(detect()["javafml"], vec!["4.0.40"]);
        custom["libraries"][0]["downloads"]["artifact"]["path"] =
            serde_json::json!("../outside.jar");
        fixture.version_json("test", &custom);
        assert!(!detect().contains_key("javafml"));
        let mut excluded = config;
        excluded["libraries"][0]["rules"] = serde_json::json!([{"action": "disallow"}]);
        fixture.version_json("test", &excluded);
        let inherited = detect();
        assert_eq!(inherited["javafml"], vec!["2.0"]);
        assert!(!dependency_is_satisfied(
            "javafml",
            "[4,)",
            &HashMap::new(),
            &inherited
        ));
        fixture.version_json(
            "parent",
            &serde_json::json!({"libraries": [{
                "name": "net.neoforged.fancymodloader:loader:2.0.17",
                "rules": [{"action": "disallow"}]
            }]}),
        );
        assert!(!detect().contains_key("javafml"));
    }

    #[test]
    fn neoforge_语言约束重建旧缓存并用于每个顶层mod() {
        let fixture = UpdateDependencyFixture::new();
        let path = fixture.mods.join("language.jar");
        write_descriptor_jar(&path, &[("META-INF/neoforge.mods.toml", "modLoader='javafml'\nloaderVersion='[5,)'\n[[mods]]\nmodId='first'\nversion='1'\n[[mods]]\nmodId='second'\nversion='1'")]);
        let mut cache = super::ModMetaCache::default();
        let mut changed = false;
        super::read_mod_metadata_with_cache(
            &path,
            "mods/language.jar",
            "neoforge",
            &mut cache,
            &mut changed,
            &mut ModArchiveBudget::default(),
        )
        .unwrap();
        cache.version = 21;
        for metadata in &mut cache.files.get_mut("mods/language.jar").unwrap().mods {
            metadata.dependencies.clear();
        }
        super::save_meta_cache(&fixture.root, "test", &cache).unwrap();
        let mut cache = super::load_meta_cache(&fixture.root, "test");
        assert_eq!(cache.version, super::META_CACHE_VERSION);
        assert!(cache.files.is_empty());
        for expected_changed in [true, false] {
            let mut changed = false;
            let parsed = super::read_mod_metadata_with_cache(
                &path,
                "mods/language.jar",
                "neoforge",
                &mut cache,
                &mut changed,
                &mut ModArchiveBudget::default(),
            )
            .unwrap();
            assert_eq!(changed, expected_changed);
            assert_eq!(parsed.len(), 2);
            for metadata in parsed {
                assert_eq!(metadata.dependencies.len(), 1);
                assert_eq!(metadata.dependencies[0].mod_id, "javafml");
                assert_eq!(metadata.dependencies[0].version_req, "[5,)");
                assert!(metadata.dependencies[0].required);
            }
            super::save_meta_cache(&fixture.root, "test", &cache).unwrap();
            cache = super::load_meta_cache(&fixture.root, "test");
        }
    }

    #[test]
    fn fml_版本规则不接受损坏常量池或无法确定版本的路径() {
        let valid = fml_lookup_constant_pool_fixture(true);
        assert_eq!(super::fml_uses_module_version(&valid), Some(true));
        assert_eq!(
            super::fml_uses_module_version(&fml_lookup_constant_pool_fixture(false)),
            Some(false)
        );
        for length in 0..valid.len() {
            assert!(super::fml_uses_module_version(&valid[..length]).is_none());
        }
        for path in ["loader.jar", "custom/loader.jar", "4.0.45/loader.jar"] {
            assert!(
                super::automatic_module_version_from_path(std::path::Path::new(path)).is_none()
            );
        }
        for (path, expected) in [
            ("loader/4.0.45/loader-4.0.45.jar", "4.0.45"),
            ("custom/loader-4.0.45.jar", "4.0.45"),
            ("custom/loader-4.0.45-beta.jar", "4.0.45-beta"),
        ] {
            assert_eq!(
                super::automatic_module_version_from_path(std::path::Path::new(path)).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn neoforge_真实jar默认依赖重建旧缓存并阻止缺失前置的下载() {
        let fixture = UpdateDependencyFixture::new();
        let path = fixture.mods.join("main.jar");
        write_descriptor_jar(
            &path,
            &[(
                "META-INF/neoforge.mods.toml",
                "[[mods]]\nmodId='main'\nversion='1'\n[[dependencies.main]]\nmodId='default_api'\nversionRange='[2,)'\n[[dependencies.main]]\nmodId='required_api'\ntype='required'\n[[dependencies.main]]\nmodId='optional_api'\ntype='optional'",
            )],
        );
        let mut cache = super::ModMetaCache::default();
        let mut changed = false;
        super::read_mod_metadata_with_cache(
            &path,
            "mods/main.jar",
            "neoforge",
            &mut cache,
            &mut changed,
            &mut ModArchiveBudget::default(),
        )
        .unwrap();
        assert!(changed);
        cache.version = 19;
        cache.files.get_mut("mods/main.jar").unwrap().mods[0].dependencies[0].required = false;
        super::save_meta_cache(&fixture.root, "test", &cache).unwrap();
        let mut cache = super::load_meta_cache(&fixture.root, "test");
        assert_eq!(cache.version, super::META_CACHE_VERSION);
        assert!(cache.files.is_empty());
        for expected_changed in [true, false] {
            let mut changed = false;
            let parsed = super::read_mod_metadata_with_cache(
                &path,
                "mods/main.jar",
                "neoforge",
                &mut cache,
                &mut changed,
                &mut ModArchiveBudget::default(),
            )
            .unwrap();
            assert_eq!(changed, expected_changed);
            let mut missing = detect_missing_dependencies(&parsed, &HashMap::new())
                .into_iter()
                .map(|issue| issue.dependency_id)
                .collect::<Vec<_>>();
            missing.sort();
            assert_eq!(missing, vec!["default_api", "required_api"]);
            super::save_meta_cache(&fixture.root, "test", &cache).unwrap();
            cache = super::load_meta_cache(&fixture.root, "test");
        }
        let result = super::validate_mod_download_dependencies(
            &fixture.root,
            "test",
            "neoforge",
            "1.21.1",
            std::slice::from_ref(&path),
            &[],
            &Default::default(),
        )
        .unwrap_err();
        assert!(result.contains("default_api"));
        assert!(result.contains("required_api"));
        assert!(!result.contains("optional_api"));
        write_descriptor_jar(
            &fixture.mods.join("apis.jar"),
            &[("META-INF/neoforge.mods.toml",
                "[[mods]]\nmodId='default_api'\nversion='2'\n[[mods]]\nmodId='required_api'\nversion='1'")],
        );
        super::validate_mod_download_dependencies(
            &fixture.root,
            "test",
            "neoforge",
            "1.21.1",
            std::slice::from_ref(&path),
            &[],
            &Default::default(),
        )
        .unwrap();
    }

    #[test]
    fn 版本范围同时支持_fabric_和_maven_格式() {
        assert!(version_matches_requirement("1.20.1", ">=1.20 <1.21"));
        assert!(!version_matches_requirement("1.21", ">=1.20 <1.21"));
        assert!(version_matches_requirement("0.15.11", "^0.15.0"));
        assert!(version_matches_requirement("0.16.0", "^0.15.0"));
        assert!(version_matches_requirement("0.0.4", "^0.0.4"));
        assert!(version_matches_requirement("0.0.5", "^0.0.4"));
        assert!(!version_matches_requirement("1.0.0", "^0.15.0"));
        assert!(version_matches_requirement("47.4.0", "[47,)"));
        assert!(!version_matches_requirement("46.0.0", "[47,)"));
        assert!(version_matches_requirement("1.20.1", "[1.20.1]"));
        assert!(version_matches_requirement("0.9.9", "<1.0.0-alpha"));
        assert!(!version_matches_requirement("1.0.0-alpha", "<1.0.0-alpha"));
        assert!(!version_matches_requirement(
            "1.0.0-alpha.1",
            "<1.0.0-alpha"
        ));
        assert!(!version_matches_requirement("1.0.0-exp.1", "1.0.0-exp"));
        assert_eq!(
            compare_versions("1.0.0", "1.0.0-beta"),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            compare_versions("1.0.0-2", "1.0.0-alpha"),
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-10", "1.0.0-2"),
            Some(std::cmp::Ordering::Greater)
        );
        assert!(version_matches_requirement(
            " custom-build ",
            "custom-build"
        ));
        assert!(!version_matches_requirement(
            "custom-build-2",
            "custom-build"
        ));
        assert!(!version_matches_requirement(
            "custom-build-2",
            ">custom-build"
        ));
    }

    #[test]
    fn fabric_自定义版本的闭区间谓词只匹配相同字符串() {
        for version in ["v1.0", "custom-build", "v1.0+build.1"] {
            for operator in ["", "=", ">=", "<=", "^", "~"] {
                let requirement = format!("{operator}{version}");
                assert!(
                    version_matches_requirement(version, &requirement),
                    "{version} {requirement}"
                );
                for other in ["v1.1", "V1.0", "custom-build-2", "1.0", "v1.0+build.2"] {
                    assert!(
                        !version_matches_requirement(other, &requirement),
                        "{other} {requirement}"
                    );
                }
            }
            for operator in [">", "<"] {
                let requirement = format!("{operator}{version}");
                assert!(!version_matches_requirement(version, &requirement));
            }
        }
        assert!(!version_matches_requirement("v1.0", ">=1.0"));
        assert!(!version_matches_requirement("v1.0", "<=1.0"));
        assert!(!version_matches_requirement("v1.0", "^1.0"));
        assert!(!version_matches_requirement("v1.0", "~1.0"));
        assert!(version_matches_requirement("v1.0", ">=v1.0 <=v1.0"));
        assert!(!version_matches_requirement("v1.0", ">=v1.0 <=v1.1"));
    }

    #[test]
    fn fabric_下载校验允许相同自定义版本闭区间且拒绝不同版本() {
        for operator in [">=", "<=", "^", "~"] {
            for (actual, accepted) in [("v1.0", true), ("v1.1", false)] {
                let fixture = UpdateDependencyFixture::new();
                fixture.installed(
                    "library.jar",
                    &serde_json::json!({"id": "custom_library", "version": actual}).to_string(),
                );
                let main = fixture.installed(
                    "main.jar",
                    &serde_json::json!({
                        "id": "main", "version": "1",
                        "schemaVersion": 1,
                        "depends": {"custom_library": format!("{operator}v1.0")}
                    })
                    .to_string(),
                );
                let result = super::validate_mod_download_dependencies(
                    &fixture.root,
                    "test",
                    "fabric",
                    "1.20.1",
                    &[main],
                    &[],
                    &Default::default(),
                );
                assert_eq!(result.is_ok(), accepted, "{actual} {operator}: {result:?}");
                if !accepted {
                    assert!(result.unwrap_err().contains("custom_library"));
                }
            }
        }
    }

    #[test]
    fn fabric_更新校验允许相同自定义版本闭区间且拒绝不同版本() {
        for operator in [">=", "<=", "^", "~"] {
            for (actual, accepted) in [("v1.0", true), ("v1.1", false)] {
                let fixture = UpdateDependencyFixture::new();
                fixture.installed(
                    "library.jar",
                    &serde_json::json!({"id": "custom_library", "version": actual}).to_string(),
                );
                fixture.installed("main.jar", r#"{"id":"main","version":"1"}"#);
                let replacement = fixture.replacement(
                    "main.jar",
                    "main-2.jar",
                    &serde_json::json!({
                        "id": "main", "version": "2",
                        "schemaVersion": 1,
                        "depends": {"custom_library": format!("{operator}v1.0")}
                    })
                    .to_string(),
                );
                let result = fixture.validate(&[replacement]);
                assert_eq!(result.is_ok(), accepted, "{actual} {operator}: {result:?}");
                if !accepted {
                    assert!(result.unwrap_err().contains("custom_library"));
                }
            }
        }
    }

    #[test]
    fn fabric_caret_排除上界核心的预发布版本() {
        assert!(!version_matches_requirement("1.0.0-alpha", "^0"));
        assert!(!version_matches_requirement("2.0.0-alpha", "^1.2.3"));
        assert!(version_matches_requirement("0.3.0-alpha", "^0.2.3"));
        assert!(version_matches_requirement("0.0.4-alpha", "^0.0.3"));
        assert!(!version_matches_requirement("1.0.0-", "^0.2.3"));
    }

    #[test]
    fn maven_多段版本正确处理区间端点及补零() {
        for (actual, requirement, expected) in [
            ("1.2.3.4", "[1.0,)", true),
            ("15.20.0.106", "[15.0,16.0)", true),
            ("15.20.0.106", "[15.20.0.106]", true),
            ("15.20.0.105", "[15.20.0.106,)", false),
            ("15.20.0.106", "(15.20.0.106,)", false),
            ("15.20.0.107", "(15.20.0.106,15.20.0.108]", true),
            ("16.0.0.0", "[15.0,16.0)", false),
            ("16.0.0.0", "[15.0,16.0]", true),
            ("1.2.3.4.5.6", "[1.2.3.4.5.5,1.2.3.4.5.7)", true),
            ("01.002.3.0.0", "[1.2.3]", true),
            (
                "1.0.18446744073709551616.2",
                "[1.0.18446744073709551615,)",
                true,
            ),
            ("15.20.0.106", "(,10.0],[15.0,16.0)", true),
        ] {
            assert_eq!(
                version_matches_requirement(actual, requirement),
                expected,
                "{actual} {requirement}"
            );
        }
    }

    #[test]
    fn maven_限定词顺序别名和分隔符遵循自身语义() {
        let ordered = [
            "1.0-alpha1",
            "1.0-beta1",
            "1.0-milestone1",
            "1.0-rc1",
            "1.0-SNAPSHOT",
            "1.0",
            "1.0-sp",
            "1.0-custom",
            "1.0-1",
            "1.0.1",
        ];
        for pair in ordered.windows(2) {
            assert_eq!(
                compare_maven_versions(pair[0], pair[1]),
                Some(std::cmp::Ordering::Less),
                "{pair:?}"
            );
        }
        for (actual, expected) in [
            ("1.0-ga", "1"),
            ("1.0-FINAL", "1"),
            ("1.0-release", "1"),
            ("1.0-cr1", "1.0-rc1"),
            ("1.0-a1", "1.0-alpha-1"),
            ("1.0b2", "1-beta-2"),
            ("1.0-m3", "1-milestone-3"),
        ] {
            assert_eq!(
                compare_maven_versions(actual, expected),
                Some(std::cmp::Ordering::Equal),
                "{actual} {expected}"
            );
        }
        assert!(version_matches_requirement(
            "1.2.3.4-rc1",
            "[1.2.3.4-beta1,1.2.3.4)"
        ));
        assert!(!version_matches_requirement("1.2.3.4-rc1", "[1.2.3.4,)"));
        assert!(version_matches_requirement("1.2.3.4-final", "[1.2.3.4]"));
        assert_eq!(
            compare_maven_versions("1.0-a", "1.0-alpha"),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            compare_maven_versions("1.0.0.X1", "1.0.0-X2"),
            Some(std::cmp::Ordering::Less)
        );
    }

    #[test]
    fn fabric_扩展版本与_maven_限定词保持各自语义() {
        assert!(version_matches_requirement("1.2.3.4", ">=1.0"));
        assert!(version_matches_requirement("01.2.3", ">=1.0"));
        assert!(version_matches_requirement("1.0.0-sp", "<1.0.0"));
        assert!(version_matches_requirement("1.0.0+build.7", "1.0.0"));
    }

    #[test]
    fn fabric_扩展版本覆盖空预发布构建标识和任意组件() {
        for (actual, requirement, expected) in [
            ("1.2.3.4.5", ">1.2.3.4.4", true),
            ("1.2.0.0.0", "1.2", true),
            ("1.2-alpha", ">=1.2-", true),
            ("1.2-", "<1.2-alpha", true),
            ("1.2-", "1.2", false),
            ("1.2+", "1.2", true),
            ("1.2+构建/分支@foo++", "1.2", true),
            ("1.2", "1.2+build.x", true),
            ("1.2-alpha.x", "1.2-alpha.x", true),
            ("1.2.3", "~1.2", true),
            ("1.3-alpha", "~1.2", false),
            ("1.3-", "~1.2", false),
            ("1.0.9", "~1", true),
            ("1.1-alpha", "~1", false),
            ("1.2-alpha", "1.2.x", true),
            ("1.3-", "1.2.x", false),
            ("1.2.9", "1.2.x.x", true),
            ("1.2.9", "1.x.2", false),
            ("1.2", "1..2", false),
            ("1.2-01", ">1.2-9", true),
            (
                "1.2-18446744073709551617",
                ">1.2-18446744073709551616",
                true,
            ),
        ] {
            assert_eq!(
                version_matches_requirement(actual, requirement),
                expected,
                "{actual} {requirement}"
            );
        }
    }

    #[test]
    fn fabric_caret_保留下界和正常范围语义() {
        assert!(version_matches_requirement("0", "^0"));
        assert!(version_matches_requirement("0.99.99", "^0"));
        assert!(version_matches_requirement("1.2.3", "^1.2.3"));
        assert!(version_matches_requirement("1.99.0-beta.2", "^1.2.3"));
        assert!(!version_matches_requirement("1.2.3-alpha", "^1.2.3"));
        assert!(version_matches_requirement("0.2.99", "^0.2.3"));
        assert!(!version_matches_requirement("0.2.2", "^0.2.3"));
        assert!(version_matches_requirement("0.0.3+build.7", "^0.0.3"));
        assert!(version_matches_requirement(
            "1.2.3-alpha.10",
            "^1.2.3-alpha.2"
        ));
        assert!(!version_matches_requirement(
            "1.2.3-alpha.1",
            "^1.2.3-alpha.2"
        ));
        assert!(version_matches_requirement("custom-build", "custom-build"));
        assert!(!version_matches_requirement(
            "custom-build-2",
            "custom-build"
        ));
    }

    #[test]
    fn 内嵌依赖使用自身版本且多个版本不会丢失() {
        fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for (name, bytes) in entries {
                writer
                    .start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(bytes).unwrap();
            }
            writer.finish().unwrap().into_inner()
        }
        let descriptors = [
            (
                "fabric.mod.json",
                r#"{"schemaVersion":1, "id":"library","version":"1.0.0","provides":["alias"]}"#,
            ),
            (
                "quilt.mod.json",
                r#"{"quilt_loader":{"id":"library","version":"1.0.0","provides":[{"id":"alias","version":"3.0.0"}]}}"#,
            ),
            (
                "META-INF/mods.toml",
                "[[mods]]\nmodId='library'\nversion='1.0.0'",
            ),
            (
                "META-INF/neoforge.mods.toml",
                "[[mods]]\nmodId='library'\nversion='1.0.0'",
            ),
            ("mcmod.info", r#"[{"modid":"library","version":"1.0.0"}]"#),
        ];
        for (descriptor, text) in descriptors {
            let loader = match descriptor {
                "fabric.mod.json" => "fabric",
                "quilt.mod.json" => "quilt",
                "META-INF/neoforge.mods.toml" => "neoforge",
                _ => "forge",
            };
            let nested = make_zip(&[(descriptor, text.as_bytes())]);
            let newer_text = text.replace("1.0.0", "2.0.0");
            let newer = make_zip(&[(descriptor, newer_text.as_bytes())]);
            let outer_metadata = match loader {
                "fabric" => {
                    r#"{"schemaVersion":1, "id":"carrier","version":"99.0.0","jars":[{"file":"META-INF/jars/library.jar"},{"file":"META-INF/jars/newer.jar"}]}"#
                }
                "quilt" => {
                    r#"{"quilt_loader":{"id":"carrier","version":"99.0.0","jars":["META-INF/jars/library.jar","META-INF/jars/newer.jar"]}}"#
                }
                _ if descriptor == "mcmod.info" => r#"[{"modid":"carrier","version":"99.0.0"}]"#,
                _ => "[[mods]]\nmodId='carrier'\nversion='99.0.0'",
            };
            let outer = make_zip(&[
                (descriptor, outer_metadata.as_bytes()),
                ("META-INF/jars/library.jar", &nested),
                ("META-INF/jars/newer.jar", &newer),
            ]);
            let outer = if matches!(loader, "forge" | "neoforge") {
                declare_fixture_jars(
                    outer,
                    &[
                        ("META-INF/jars/library.jar", "library", "1.0.0"),
                        ("META-INF/jars/newer.jar", "library", "2.0.0"),
                    ],
                )
            } else {
                outer
            };
            let mut archive = zip::ZipArchive::new(Cursor::new(outer)).unwrap();
            let mut budget = ModArchiveBudget::default();
            super::validate_mod_archive(&mut archive, &mut budget).unwrap();
            let metadata =
                super::parse_zip_archive(&mut archive, "carrier.jar", loader, &mut budget).unwrap();
            assert_eq!(metadata.len(), 1);
            let versions = collect_provided_mod_versions(&metadata);
            assert_eq!(versions["library"], vec!["1.0.0", "2.0.0"], "{descriptor}");
            assert!(dependency_is_satisfied(
                "library",
                ">=2.0.0",
                &versions,
                &HashMap::new()
            ));
            assert!(!dependency_is_satisfied(
                "library",
                ">=3.0.0",
                &versions,
                &HashMap::new()
            ));
            if descriptor == "quilt.mod.json" {
                assert_eq!(versions["alias"], vec!["3.0.0"]);
            } else if descriptor == "fabric.mod.json" {
                assert_eq!(versions["alias"], vec!["1.0.0", "2.0.0"]);
            }
        }
    }

    #[test]
    fn 通用包内嵌提供者按生效描述符隔离() {
        fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for (name, bytes) in entries {
                writer
                    .start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(bytes).unwrap();
            }
            writer.finish().unwrap().into_inner()
        }
        let nested = make_zip(&[
            (
                "fabric.mod.json",
                br#"{"id":"fabric_library","version":"1.0.0"}"#,
            ),
            (
                "quilt.mod.json",
                br#"{"quilt_loader":{"id":"quilt_library","version":"2.0.0"}}"#,
            ),
            (
                "META-INF/mods.toml",
                b"[[mods]]\nmodId='forge_library'\nversion='3.0.0'",
            ),
            (
                "META-INF/neoforge.mods.toml",
                b"[[mods]]\nmodId='neoforge_library'\nversion='4.0.0'",
            ),
        ]);
        let outer = make_zip(&[
            ("fabric.mod.json", br#"{"schemaVersion":1, "id":"carrier","version":"99.0.0","jars":[{"file":"META-INF/jars/library.jar"}]}"#),
            ("quilt.mod.json", br#"{"quilt_loader":{"id":"carrier","version":"99.0.0","jars":["META-INF/jars/library.jar"]}}"#),
            ("META-INF/mods.toml", b"[[mods]]\nmodId='carrier'\nversion='99.0.0'"),
            ("META-INF/neoforge.mods.toml", b"[[mods]]\nmodId='carrier'\nversion='99.0.0'"),
            ("META-INF/jars/library.jar", &nested),
        ]);
        let outer =
            declare_fixture_jars(outer, &[("META-INF/jars/library.jar", "library", "1.0.0")]);
        for loader in ["fabric", "quilt", "forge", "neoforge"] {
            let mut archive = zip::ZipArchive::new(Cursor::new(&outer)).unwrap();
            let metadata = super::parse_zip_archive(
                &mut archive,
                "carrier.jar",
                loader,
                &mut ModArchiveBudget::default(),
            )
            .unwrap();
            assert_eq!(metadata.len(), 4);
            let provided =
                collect_provided_mod_versions(&select_active_metadata(&metadata, loader));
            assert_eq!(provided.len(), 2);
            assert!(provided.contains_key(&format!("{}_library", loader)));
        }
    }

    #[test]
    fn 多个内嵌_jar_共用累计预算并返回超限错误() {
        fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
            let cursor = Cursor::new(Vec::new());
            let mut writer = zip::ZipWriter::new(cursor);
            for (name, bytes) in entries {
                writer
                    .start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(bytes).unwrap();
            }
            writer.finish().unwrap().into_inner()
        }

        let nested = make_zip(&[(
            "fabric.mod.json",
            br#"{"id":"embedded_test","version":"1.0.0"}"#,
        )]);
        let metadata = serde_json::json!({
            "schemaVersion": 1,
            "jars": [{ "file": "META-INF/jars/embedded.jar" }]
        });
        let mut budget = ModArchiveBudget::new(100, 16 * 1024 * 1024, 1);

        for index in 0..2 {
            let outer = make_zip(&[("META-INF/jars/embedded.jar", nested.as_slice())]);
            let mut archive = zip::ZipArchive::new(Cursor::new(outer)).unwrap();
            budget.record_archive(&mut archive).unwrap();
            let result = collect_embedded_provided_mod_versions(
                &mut archive,
                &metadata,
                "fabric",
                0,
                &mut budget,
            );
            if index == 0 {
                assert_eq!(result.unwrap()["embedded_test"], vec!["1.0.0"]);
            } else {
                let error = result.unwrap_err();
                assert!(error.contains("内嵌 JAR 累计数量超过检测限制"));
            }
        }
    }

    #[test]
    fn 检测普通前置和运行环境的版本范围() {
        let target = ModMetadata {
            file: "mods/target.jar".to_string(),
            mod_id: "target".to_string(),
            name: "Target".to_string(),
            version: "1.0.0".to_string(),
            loader: "fabric".to_string(),
            server_only: false,
            provides: Vec::new(),
            provided_versions: HashMap::new(),
            embedded_mods: Vec::new(),
            jarjar: None,
            rules: Default::default(),
            dependencies: vec![
                DependencyRequirement {
                    mod_id: "dependency".to_string(),
                    version_req: ">=2.0.0".to_string(),
                    required: true,
                    alternatives: None,
                    unless: None,
                },
                DependencyRequirement {
                    mod_id: "minecraft".to_string(),
                    version_req: ">=1.20 <1.21".to_string(),
                    required: true,
                    alternatives: None,
                    unless: None,
                },
                DependencyRequirement {
                    mod_id: "java".to_string(),
                    version_req: ">=17".to_string(),
                    required: true,
                    alternatives: None,
                    unless: None,
                },
                DependencyRequirement {
                    mod_id: "fabricloader".to_string(),
                    version_req: ">=0.15".to_string(),
                    required: true,
                    alternatives: None,
                    unless: None,
                },
            ],
        };
        let dependency = ModMetadata {
            file: "mods/dependency.jar".to_string(),
            mod_id: "dependency".to_string(),
            name: "Dependency".to_string(),
            version: "1.5.0".to_string(),
            loader: "fabric".to_string(),
            server_only: false,
            provides: Vec::new(),
            provided_versions: HashMap::new(),
            embedded_mods: Vec::new(),
            jarjar: None,
            rules: Default::default(),
            dependencies: Vec::new(),
        };
        let runtime = HashMap::from([
            ("minecraft".to_string(), vec!["1.20.1".to_string()]),
            ("java".to_string(), vec!["17".to_string()]),
            ("fabricloader".to_string(), vec!["0.15.11".to_string()]),
        ]);
        let issues = detect_missing_dependencies(&[target, dependency], &runtime);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].dependency_id, "dependency");
    }

    #[test]
    fn 未知内建版本不误报且已知版本严格判断() {
        let installed = HashMap::new();
        let runtime = HashMap::from([
            ("java".to_string(), vec!["17".to_string()]),
            ("fabricloader".to_string(), Vec::new()),
        ]);
        assert!(!dependency_is_satisfied("mixin", ">=0.8", &installed, &runtime));
        assert!(dependency_is_satisfied("fabricloader", ">=0.14", &installed, &runtime));
        assert!(!dependency_is_satisfied(
            "java", ">=21", &installed, &runtime
        ));
    }

    #[test]
    fn 内容身份不只依赖文件大小() {
        let fixture = UpdateDependencyFixture::new();
        let path = fixture.mods.join("content.jar");
        let rel = "mods/content.jar";
        let mut cache = super::ModMetaCache::default();
        std::fs::write(&path, b"aaaa").unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let read = |cache: &mut super::ModMetaCache| {
            let mut changed = false;
            assert!(super::read_mod_metadata_with_cache(
                &path, rel, "fabric", cache, &mut changed, &mut ModArchiveBudget::default(),
            ).is_err());
            assert!(changed);
            cache.files[rel].content_sha1.clone()
        };
        let first = read(&mut cache);
        std::fs::write(&path, b"bbbb").unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(modified).unwrap();
        assert_ne!(first, read(&mut cache));
    }

    #[test]
    fn 运行时只采用子层有效加载器库并按双向版本约束校验更新() {
        for (child, parent, rejected, accepted) in [
            ("0.14.0", "0.16.0", ">=0.15", "<0.15"),
            ("0.16.0", "0.14.0", "<0.15", ">=0.15"),
        ] {
            let fixture = UpdateDependencyFixture::new();
            fixture.version_json(
                "parent",
                &serde_json::json!({
                    "clientVersion": "1.19.4",
                    "libraries": [{"name": format!("net.fabricmc:fabric-loader:{parent}")}]
                }),
            );
            fixture.version_json(
                "test",
                &serde_json::json!({
                    "inheritsFrom": "parent", "mcVersion": "1.20.1",
                    "libraries": [{"name": format!("net.fabricmc:fabric-loader:{child}")}]
                }),
            );
            let runtime = super::detect_instance_runtime_versions(
                &fixture.root,
                "test",
                "",
                "fabric",
                Some(17),
            );
            assert_eq!(runtime["fabricloader"], vec![child]);
            assert_eq!(runtime["fabric-loader"], vec![child]);
            assert_eq!(runtime["minecraft"], vec!["1.20.1"]);
            assert_eq!(runtime["java"], vec!["17"]);
            assert!(!dependency_is_satisfied(
                "fabricloader",
                rejected,
                &HashMap::new(),
                &runtime,
            ));
            assert!(dependency_is_satisfied(
                "fabricloader",
                accepted,
                &HashMap::new(),
                &runtime,
            ));
            let old = fixture.installed("main.jar", r#"{"id":"main","version":"1"}"#);
            let original = std::fs::read(&old).unwrap();
            for (requirement, allowed) in [(rejected, false), (accepted, true)] {
                let updated = serde_json::json!({
                    "schemaVersion":1, "id": "main", "version": "2", "depends": {"fabricloader": requirement}
                })
                .to_string();
                let replacement = fixture.replacement("main.jar", "main-2.jar", &updated);
                let result = fixture.validate(std::slice::from_ref(&replacement));
                if allowed {
                    result.unwrap();
                } else {
                    assert!(result.unwrap_err().contains("fabricloader"));
                }
                assert_eq!(std::fs::read(&old).unwrap(), original);
                assert!(!replacement.2.exists());
            }
        }
    }

    #[test]
    fn 运行时库遵循当前系统规则且三种旧声明字段均不能混入() {
        let current_os = match std::env::consts::OS {
            "macos" => "osx",
            os => os,
        };
        let other_os = if current_os == "windows" {
            "linux"
        } else {
            "windows"
        };
        for inherited in [false, true] {
            for mut config in [
                serde_json::json!({"loaderVersion": "0.14.0"}),
                serde_json::json!({"loader_version": "0.14.0"}),
                serde_json::json!({"loader": {"type": "fabric", "version": "0.14.0"}}),
            ] {
                let fixture = UpdateDependencyFixture::new();
                config["libraries"] = serde_json::json!([
                    {"name": "net.fabricmc:fabric-loader:0.16.0",
                     "rules": [{"action": "allow", "os": {"name": current_os}}]},
                    {"name": "net.fabricmc:fabric-loader:0.14.0",
                     "rules": [{"action": "allow", "os": {"name": other_os}}]}
                ]);
                config["javaVersion"] = serde_json::json!({"majorVersion": 21});
                if inherited {
                    config["inheritsFrom"] = serde_json::json!("parent");
                    fixture.version_json(
                        "parent",
                        &serde_json::json!({
                            "libraries": [{"name": "net.fabricmc:fabric-loader:0.18.0"}]
                        }),
                    );
                }
                fixture.version_json("test", &config);
                let runtime = super::detect_instance_runtime_versions(
                    &fixture.root,
                    "test",
                    "1.20.1",
                    "fabric",
                    None,
                );
                assert_eq!(runtime["fabricloader"], vec!["0.16.0"]);
                assert!(!dependency_is_satisfied(
                    "fabricloader",
                    "<0.15",
                    &HashMap::new(),
                    &runtime,
                ));
                assert!(!dependency_is_satisfied(
                    "fabricloader",
                    ">=0.17",
                    &HashMap::new(),
                    &runtime,
                ));
                assert!(dependency_is_satisfied(
                    "fabricloader",
                    ">=0.15",
                    &HashMap::new(),
                    &runtime,
                ));
                assert!(runtime["java"].is_empty());
            }
        }
    }

    #[test]
    fn 缺失版本配置保留mc与实际java且父配置缺失只降级到子库() {
        let fixture = UpdateDependencyFixture::new();
        let runtime = super::detect_instance_runtime_versions(
            &fixture.root,
            "test",
            "1.20.1",
            "fabric",
            Some(17),
        );
        assert_eq!(runtime["minecraft"], vec!["1.20.1"]);
        assert_eq!(runtime["java"], vec!["17"]);
        assert!(runtime["fabricloader"].is_empty());
        fixture.version_json(
            "test",
            &serde_json::json!({
                "inheritsFrom": "missing_parent", "mcVersion": "1.19.4",
                "loaderVersion": "0.16.0",
                "libraries": [{"name": "net.fabricmc:fabric-loader:0.14.0"}]
            }),
        );
        let runtime = super::detect_instance_runtime_versions(
            &fixture.root,
            "test",
            "1.20.1",
            "fabric",
            Some(17),
        );
        assert_eq!(runtime["minecraft"], vec!["1.20.1"]);
        assert_eq!(runtime["java"], vec!["17"]);
        assert_eq!(runtime["fabricloader"], vec!["0.14.0"]);
        assert!(!dependency_is_satisfied(
            "fabricloader",
            ">=0.15",
            &HashMap::new(),
            &runtime,
        ));
        fixture.version_json(
            "test",
            &serde_json::json!({
                "inheritsFrom": "missing_parent", "loaderVersion": "0.16.0",
                "libraries": [{"name": "net.fabricmc:fabric-loader:0.14.0",
                    "rules": [{"action": "disallow"}]}]
            }),
        );
        let runtime = super::detect_instance_runtime_versions(
            &fixture.root,
            "test",
            "1.20.1",
            "fabric",
            None,
        );
        assert_eq!(runtime["fabricloader"], vec!["0.16.0"]);
    }

    #[test]
    fn mod写入校验使用选定的java版本() {
        let fixture = UpdateDependencyFixture::new();
        let candidate = fixture.installed(
            "requires-java.jar",
            r#"{"schemaVersion":1,"id":"requires_java","version":"1.0.0","depends":{"java":">=21"}}"#,
        );
        for (major, allowed) in [(17, false), (21, true)] {
            let java = super::ModJavaRuntime {
                arch: Some("x86_64"),
                info: Some(crate::java_detect::JavaInfo {
                    path: String::new(), version: major.to_string(), major,
                    is_64_bit: true, requires_confirmation: false,
                }),
            };
            let files = std::slice::from_ref(&candidate);
            let result = super::validate_mod_download_dependencies(
                &fixture.root, "test", "fabric", "1.20.1", files, &[], &java,
            );
            assert_eq!(result.is_ok(), allowed, "{result:?}");
        }
    }

    #[test]
    fn java_兼容性只使用实际探测版本且未知时不采用推荐值() {
        let root = std::env::temp_dir().join(format!("oaoi-java-runtime-{}", std::process::id()));
        let version_dir = root.join("versions").join("instance");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("instance.json"),
            br#"{"javaVersion":{"majorVersion":21}}"#,
        )
        .unwrap();
        let runtime =
            super::detect_instance_runtime_versions(&root, "instance", "1.20.5", "fabric", Some(8));
        assert_eq!(runtime["java"], vec!["8"]);
        assert!(!dependency_is_satisfied(
            "java",
            ">=21",
            &HashMap::new(),
            &runtime
        ));
        let unknown =
            super::detect_instance_runtime_versions(&root, "instance", "1.20.5", "fabric", None);
        assert!(unknown["java"].is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mods_toml_根据内建依赖区分_neoforge() {
        assert_eq!(
            forge_descriptor_loader(
                r#"
                    [[dependencies.example]]
                    modId = "neoforge"
                    type = "required"
                "#
            ),
            "neoforge"
        );
        assert_eq!(forge_descriptor_loader("modLoader = \"javafml\""), "forge");
    }

    #[test]
    fn 旧版_forge_mcmod_info_可以识别() {
        let parsed = parse_mcmod_info(
            "mods/legacy.jar",
            r#"[
                {
                    "modid": "legacy_mod",
                    "name": "Legacy Mod",
                    "version": "1.2.3",
                    "requiredMods": ["Forge@[10.13.4,)"]
                }
            ]"#,
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].mod_id, "legacy_mod");
        assert_eq!(parsed[0].loader, "forge");
        assert_eq!(parsed[0].dependencies[0].mod_id, "Forge");
        assert_eq!(parsed[0].dependencies[0].version_req, "[10.13.4,)");
    }

    #[test]
    fn quilt_可选依赖和显式提供版本可以识别() {
        let parsed = parse_quilt_value(
            "mods/quilt.jar",
            &serde_json::json!({
                "quilt_loader": {
                    "id": "quilt_mod",
                    "version": "2.0.0",
                    "depends": [
                        { "id": "optional_dep", "versions": ">=1", "optional": true },
                        { "id": "required_dep", "versions": ">=2" }
                    ],
                    "provides": [
                        "plain_alias",
                        { "id": "versioned_alias", "version": "3.4.5" }
                    ]
                }
            }),
        );
        assert!(!parsed[0].dependencies[0].required);
        assert!(parsed[0].dependencies[1].required);
        let versions = collect_provided_mod_versions(&parsed);
        assert_eq!(versions["plain_alias"], vec!["2.0.0"]);
        assert_eq!(versions["versioned_alias"], vec!["3.4.5"]);
    }

    #[test]
    fn quilt_对象形式的可选依赖可以识别() {
        let parsed = parse_quilt_value(
            "mods/quilt-map.jar",
            &serde_json::json!({
                "quilt_loader": {
                    "id": "quilt_map_mod",
                    "version": "1.0.0",
                    "depends": {
                        "optional_dep": { "versions": ">=1", "optional": true },
                        "required_dep": ">=2"
                    }
                }
            }),
        );
        assert_eq!(parsed[0].dependencies.len(), 2);
        let optional = parsed[0]
            .dependencies
            .iter()
            .find(|item| item.mod_id == "optional_dep")
            .unwrap();
        assert!(!optional.required);
        assert_eq!(optional.version_req, ">=1");
        let required = parsed[0]
            .dependencies
            .iter()
            .find(|item| item.mod_id == "required_dep")
            .unwrap();
        assert!(required.required);
        assert_eq!(required.version_req, ">=2");
    }
}
