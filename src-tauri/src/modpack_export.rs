use crate::instance::{
    cf_api_key, detect_loader, infer_mc_version, load_mod_runtime_snapshot, resolve_game_dir,
    safe_join, safe_path_name, version_dir,
};
use serde::Serialize;
use sha2::{Digest, Sha512};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::Emitter;

use crate::mod_update::{
    load_cached_mrpack_downloads, load_export_mod_files, load_verified_curseforge_sources,
    pending_mod_export_directories, recover_mod_update_transaction_for_read,
    require_instance_directory_token, require_published_instance_token, CachedModFile,
    MrpackDownloadCacheEntry,
};
use crate::modpack::{
    sanitize_name, strip_modpack_archive_suffix, MAX_MODPACK_ARCHIVE_ENTRIES,
    MAX_MODPACK_ENTRY_SIZE, MAX_MODPACK_FILE_URLS, MAX_MODPACK_MANIFEST_FILES,
    MAX_MODPACK_MANIFEST_SIZE, MAX_MODPACK_TOTAL_SIZE, MAX_MODPACK_URL_LENGTH,
};
use crate::modpack_sources::{curseforge_content_class_id, CurseForgeFileSource};

#[cfg(test)]
const MOD_UPDATE_CACHE_DIR: &str = "launcher-data";
#[cfg(test)]
const MOD_UPDATE_CACHE_SUBDIR: &str = "mod-update-cache";
const MODRINTH_VERSION_FILES_API: &str = "https://api.modrinth.com/v2/version_files";
const CURSEFORGE_FINGERPRINTS_API: &str = "https://api.curseforge.com/v1/fingerprints/432";
const CURSEFORGE_MODS_API: &str = "https://api.curseforge.com/v1/mods";
static EXPORT_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub path: String,
    pub format: String,
    pub total_files: usize,
    pub linked_files: usize,
    pub bundled_files: usize,
    pub warnings: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportItem {
    pub path: String,
    pub label: String,
    pub kind: String,
    pub size: u64,
    pub count: usize,
    pub default_checked: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mrpack_blocked_paths: Vec<String>,
}

#[derive(Serialize)]
pub struct ExportPreview {
    items: Vec<ExportItem>,
    warnings: Vec<String>,
}

#[derive(Clone)]
struct FileCandidate {
    rel: String,
    size: u64,
    sha1: String,
    sha512: String,
    cf_fingerprint: u32,
}

#[derive(Clone)]
struct PackageFile {
    rel: String,
    path: PathBuf,
}

#[derive(Clone)]
struct MrResolved {
    downloads: Vec<String>,
}

#[derive(Clone)]
struct CfResolved {
    project_id: u32,
    file_id: u32,
    file_name: Option<String>,
    class_id: Option<u64>,
    downloads: Vec<String>,
}

impl From<CurseForgeFileSource> for CfResolved {
    fn from(source: CurseForgeFileSource) -> Self {
        Self {
            project_id: source.project_id,
            file_id: source.file_id,
            file_name: Some(source.file_name),
            class_id: source.class_id,
            downloads: source.downloads,
        }
    }
}

#[tauri::command]
pub async fn export_modpack(
    app_handle: tauri::AppHandle,
    game_dir: String,
    name: String,
    format: String,
    export_name: Option<String>,
    export_version: Option<String>,
    output_dir: Option<String>,
    include_paths: Vec<String>,
    expected_instance_identity: String,
) -> Result<ExportResult, String> {
    tokio::task::spawn_blocking(move || {
        export_modpack_blocking(
            &app_handle,
            &game_dir,
            &name,
            &format,
            export_name.as_deref(),
            export_version.as_deref(),
            output_dir.as_deref(),
            include_paths,
            &expected_instance_identity,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_modpack_export_items(
    game_dir: String,
    name: String,
    expected_instance_identity: String,
) -> Result<ExportPreview, String> {
    tokio::task::spawn_blocking(move || {
        get_modpack_export_items_blocking(&game_dir, &name, &expected_instance_identity)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn export_modpack_blocking(
    app_handle: &tauri::AppHandle,
    game_dir: &str,
    name: &str,
    format: &str,
    export_name: Option<&str>,
    export_version: Option<&str>,
    output_dir: Option<&str>,
    include_paths: Vec<String>,
    expected_instance_identity: &str,
) -> Result<ExportResult, String> {
    emit_export_progress(app_handle, name, "prepare", 0, 100, "Preparing export...");
    let safe_name = safe_path_name(name, "version name")?;
    let mutation_lock = crate::mod_manager::mod_mutation_lock(game_dir, &safe_name)?;
    let _mutation_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    let game_root = resolve_game_dir(game_dir);
    let inst_dir = version_dir(&game_root, &safe_name);
    require_published_instance_token(&inst_dir, expected_instance_identity)?;
    let verify_instance = || {
        require_instance_directory_token(&inst_dir, expected_instance_identity).map(|_| ())
    };
    let include_paths = normalize_selected_paths(include_paths)?;
    let _file_task = crate::instance::begin_file_task()?;
    let recovery_warning = recover_selected_export_content(
        &game_root, &safe_name, &inst_dir, &include_paths,
    )?;
    verify_instance()?;

    let (runtime, sources) = load_mod_runtime_snapshot(&game_root, &safe_name)?;
    let _runtime_files = crate::fabric_upgrade::lock_current_version_sources(&sources)?;
    let instance_json: serde_json::Value = serde_json::from_slice(
        &sources.first().ok_or("没有找到导出实例的版本配置")?.contents,
    ).map_err(|error| error.to_string())?;
    let raw_pack_name = export_name
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            instance_json["name"]
                .as_str()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or(&safe_name)
        .trim()
        .to_string();
    let mut pack_name = strip_modpack_archive_suffix(&raw_pack_name);
    if pack_name.trim().is_empty() {
        pack_name = strip_modpack_archive_suffix(&safe_name);
    }
    if pack_name.trim().is_empty() {
        pack_name = safe_name.clone();
    }
    let mut export_base_name = sanitize_name(&pack_name);
    export_base_name = strip_modpack_archive_suffix(&export_base_name);
    if export_base_name.trim().is_empty() {
        export_base_name = strip_modpack_archive_suffix(&safe_name);
    }
    if export_base_name.trim().is_empty() {
        export_base_name = safe_name.clone();
    }
    let pack_version = export_version
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("1.0.0")
        .to_string();
    let mc_version = export_minecraft_version(&runtime.json)?;
    let (loader_type, loader_version) = resolve_export_loader(&runtime.json, &safe_name)?;
    // 从实例取整合包自己的建议值，不能把按 Mod 数量估算的结果写回清单。
    let pack_memory = runtime.json["packRecommendedMemory"].as_u64()
        .or_else(|| {
            if runtime.json["memorySource"].as_str() == Some("pack") {
                runtime.json["recommendedMemory"].as_u64()
            } else {
                None
            }
        })
        .and_then(|value| u32::try_from(value).ok());
    crate::modpack::validate_declared_loader_version(
        &loader_type,
        &export_loader_version(&loader_type, &mc_version, &loader_version),
    )?;

    let selected_paths = include_paths
        .into_iter()
        .map(|relative| actual_export_relative_path(&inst_dir, &relative)?
            .ok_or_else(|| format!("已勾选的导出项已消失或变为链接：{relative}")))
        .collect::<Result<HashSet<_>, _>>()?;
    if selected_paths.is_empty() {
        return Err("No files selected for export".to_string());
    }
    // 持有实例文件锁再检查游戏状态，避免归档时 Minecraft 同时写入区块。
    if selected_paths.iter().any(|path| {
        path.split('/').next().is_some_and(|root| root.eq_ignore_ascii_case("saves"))
    }) && crate::launch::is_instance_running(game_dir, &safe_name)?
    {
        return Err("当前实例正在启动或运行，请退出游戏后再导出存档".to_string());
    }

    let export_format = normalize_format(format);
    let http = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(60))
        .user_agent("oaoi-launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;

    let export_dir = resolve_export_directory(&game_root, output_dir);
    if export_dir.exists() && !export_dir.is_dir() {
        return Err(format!(
            "Export location is not a directory: {}",
            export_dir.display()
        ));
    }
    std::fs::create_dir_all(&export_dir).map_err(|e| e.to_string())?;

    let mut source_warnings = Vec::new();
    match export_format.as_str() {
        "modrinth" | "mrpack" => {
            emit_export_progress(
                app_handle,
                name,
                "scan",
                5,
                100,
                "Scanning selected files...",
            );
            let package_paths = collect_package_paths(&inst_dir, &selected_paths)?;
            let _package_files = hold_package_files_for_export(&inst_dir, &package_paths)?;
            let cached_mrpack_downloads = load_cached_mrpack_downloads(
                &game_root,
                &safe_name,
                &mc_version,
                &loader_type,
                package_paths.iter().map(|file| (file.rel.as_str(), file.path.as_path())),
            );
            let (candidates, mut mr_matches) = collect_mrpack_candidates_with_cache(
                app_handle,
                name,
                package_paths,
                &cached_mrpack_downloads,
            )?;
            let mut cached_cf_matches =
                load_cached_curseforge_matches(&game_root, &safe_name, &candidates);
            extend_verified_curseforge_matches_for_mrpack(
                &game_root,
                &safe_name,
                &candidates,
                &mut cached_cf_matches,
                &mut source_warnings,
            );
            emit_export_progress(
                app_handle,
                name,
                "cache",
                20,
                100,
                "Reading cached platform links...",
            );
            let mr_candidates: Vec<FileCandidate> = candidates
                .iter()
                .filter(|item| {
                    !mr_matches
                        .get(&item.sha1)
                        .is_some_and(|matched| has_mrpack_download(&matched.downloads))
                })
                .cloned()
                .collect();
            if !mr_candidates.is_empty() {
                emit_export_progress(
                    app_handle,
                    name,
                    "lookup",
                    30,
                    100,
                    "Checking Modrinth fallback files...",
                );
                mr_matches.extend(lookup_modrinth_hashes(&http, &mr_candidates));
            }
            let cf_candidates: Vec<FileCandidate> = candidates
                .iter()
                .filter(|item| {
                    !mr_matches
                        .get(&item.sha1)
                        .is_some_and(|matched| has_mrpack_download(&matched.downloads))
                        && !cached_cf_matches
                            .get(&item.sha1)
                            .is_some_and(|matched| has_mrpack_download(&matched.downloads))
                })
                .cloned()
                .collect();
            let mut cf_matches = cached_cf_matches;
            if !cf_candidates.is_empty() {
                emit_export_progress(
                    app_handle,
                    name,
                    "lookup",
                    45,
                    100,
                    "Checking CurseForge fallback files...",
                );
                let matches = lookup_curseforge_fingerprints(
                    &http, &cf_candidates, CurseForgeExportLookup::Downloads,
                );
                for item in &cf_candidates {
                    if let Some(file) = matches
                        .get(&item.sha1)
                        .and_then(|files| curseforge_match_for_mrpack(&item.rel, files))
                    {
                        let resolved = cf_matches.entry(item.sha1.clone())
                            .or_insert_with(|| file.clone());
                        if !has_mrpack_download(&resolved.downloads)
                            && has_mrpack_download(&file.downloads)
                        {
                            *resolved = file.clone();
                        }
                    }
                }
            }
            emit_export_progress(
                app_handle,
                name,
                "write",
                70,
                100,
                "Writing modpack archive...",
            );
            export_mrpack(
                &export_dir,
                &inst_dir,
                &export_base_name,
                &pack_name,
                &pack_version,
                &mc_version,
                &loader_type,
                &loader_version,
                pack_memory,
                &candidates,
                &mr_matches,
                &cf_matches,
                &selected_paths,
                &verify_instance,
            )
        }
        "curseforge" | "cf" => {
            emit_export_progress(
                app_handle,
                name,
                "scan",
                5,
                100,
                "Reading cached file sources...",
            );
            let package_files = collect_package_paths(&inst_dir, &selected_paths)?;
            let _package_files = hold_package_files_for_export(&inst_dir, &package_files)?;
            let mut cf_matches = load_cached_curseforge_matches_for_packages(
                &game_root,
                &safe_name,
                &package_files,
                &mut source_warnings,
            )?;
            let cached_projects = cf_matches
                .values()
                .filter(|file| file.file_name.is_some() && file.class_id.is_none())
                .map(|file| file.project_id)
                .collect();
            let classes = lookup_curseforge_project_classes(&http, &cached_projects);
            for file in cf_matches.values_mut() {
                file.class_id = file
                    .class_id
                    .or_else(|| classes.get(&file.project_id).copied());
            }
            let fallback_paths: Vec<PackageFile> = package_files
                .iter()
                .filter(|item| {
                    !cf_matches
                        .get(&item.rel)
                        .is_some_and(|cf| curseforge_link_preserves_path(&item.rel, cf))
                })
                .cloned()
                .collect();
            if !fallback_paths.is_empty() {
                emit_export_progress(
                    app_handle,
                    name,
                    "lookup",
                    25,
                    100,
                    "Checking missing CurseForge IDs...",
                );
                let fallback_candidates = hash_package_paths(app_handle, name, fallback_paths)?;
                let fallback_matches = lookup_curseforge_fingerprints(
                    &http, &fallback_candidates, CurseForgeExportLookup::Manifest,
                );
                cf_matches.extend(select_curseforge_manifest_matches(
                    &fallback_candidates,
                    &fallback_matches,
                ));
            }
            emit_export_progress(
                app_handle,
                name,
                "write",
                70,
                100,
                "Writing modpack archive...",
            );
            export_curseforge_pack(
                &export_dir,
                &inst_dir,
                &export_base_name,
                &pack_name,
                &pack_version,
                &mc_version,
                &loader_type,
                &loader_version,
                pack_memory,
                &package_files,
                &cf_matches,
                &selected_paths,
                &verify_instance,
            )
        }
        other => Err(format!("Unsupported export format: {}", other)),
    }
    .map(|mut result| {
        result.warnings.extend(recovery_warning);
        result.warnings.extend(source_warnings);
        emit_export_progress(app_handle, name, "done", 100, 100, "Export complete");
        result
    })
    .inspect_err(|e| emit_export_progress(app_handle, name, "error", 0, 0, e))
}

fn emit_export_progress(
    app_handle: &tauri::AppHandle,
    name: &str,
    stage: &str,
    current: usize,
    total: usize,
    detail: &str,
) {
    let _ = app_handle.emit(
        "modpack-export-progress",
        serde_json::json!({
            "name": name,
            "stage": stage,
            "current": current,
            "total": total,
            "detail": detail,
        }),
    );
}

fn export_mrpack(
    export_dir: &Path,
    inst_dir: &Path,
    safe_name: &str,
    pack_name: &str,
    pack_version: &str,
    mc_version: &str,
    loader_type: &str,
    loader_version: &str,
    pack_memory: Option<u32>,
    candidates: &[FileCandidate],
    mr_matches: &HashMap<String, MrResolved>,
    cf_matches: &HashMap<String, CfResolved>,
    selected_paths: &HashSet<String>,
    verify_instance: &impl Fn() -> Result<(), String>,
) -> Result<ExportResult, String> {
    let out_path = export_dir.join(format!("{}.mrpack", safe_name));
    let mut linked = 0usize;
    let mut warnings = Vec::new();
    let mut manifest_files = Vec::new();
    let mut bundled_paths = HashSet::new();
    let mut linked_paths = HashSet::new();
    let mut blocked_paths = Vec::new();

    for item in candidates {
        let mr = mr_matches.get(&item.sha1);
        let cf = cf_matches.get(&item.sha1);
        let mut downloads = mr
            .into_iter()
            .flat_map(|matched| allowed_mrpack_downloads(&matched.downloads))
            .collect::<Vec<_>>();
        if downloads.is_empty() {
            downloads.extend(
                cf.into_iter()
                    .flat_map(|matched| allowed_mrpack_downloads(&matched.downloads)),
            );
        }
        if !downloads.is_empty() {
            manifest_files.push(serde_json::json!({
                "path": item.rel,
                "hashes": {
                    "sha1": item.sha1,
                    "sha512": item.sha512,
                },
                "downloads": downloads,
                "fileSize": item.size,
            }));
            linked += 1;
            linked_paths.insert(item.rel.clone());
        } else if mr.is_some_and(|matched| !matched.downloads.is_empty()) || cf.is_some() {
            // 已核实的 CurseForge 文件即使缺少下载地址，也不能按未知来源打包。
            blocked_paths.push(item.rel.as_str());
        } else {
            bundled_paths.insert(item.rel.clone());
        }
    }

    if !blocked_paths.is_empty() {
        return Err(format!(
            "{} 个文件没有 Modrinth 支持的下载地址。请更换这些文件的来源，或改用 CurseForge 格式。\n{}",
            blocked_paths.len(),
            blocked_paths.join("\n")
        ));
    }
    if !bundled_paths.is_empty() {
        warnings.push(format!(
            "{} 个本地文件已打包到 overrides，公开分享前请确认有分发许可",
            bundled_paths.len()
        ));
    }

    let mut dependencies = serde_json::Map::new();
    dependencies.insert(
        "minecraft".to_string(),
        serde_json::Value::String(mc_version.to_string()),
    );
    if loader_type != "vanilla" {
        let export_loader_version = export_loader_version(loader_type, mc_version, loader_version);
        crate::modpack::validate_declared_loader_version(loader_type, &export_loader_version)?;
        dependencies.insert(
            mr_loader_key(loader_type).to_string(),
            serde_json::Value::String(export_loader_version),
        );
    }

    let mut manifest = serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": pack_version,
        "name": pack_name,
        "summary": "Exported by oaoi",
        "files": manifest_files,
        "dependencies": dependencies,
    });
    if let Some(memory_mb) = pack_memory {
        manifest["recommendedMemory"] = serde_json::json!(memory_mb);
    }

    verify_instance()?;
    let (out_path, override_count) = write_zip(&out_path, |zip| {
        write_json_file(zip, "modrinth.index.json", &manifest)?;
        let count = write_standard_overrides(zip, inst_dir, &bundled_paths, selected_paths, &linked_paths)?;
        verify_instance()?;
        Ok(count)
    })?;

    Ok(ExportResult {
        path: out_path.to_string_lossy().to_string(),
        format: "modrinth".to_string(),
        total_files: linked + override_count,
        linked_files: linked,
        bundled_files: override_count,
        warnings,
    })
}

fn export_curseforge_pack(
    export_dir: &Path,
    inst_dir: &Path,
    safe_name: &str,
    pack_name: &str,
    pack_version: &str,
    mc_version: &str,
    loader_type: &str,
    loader_version: &str,
    pack_memory: Option<u32>,
    package_files: &[PackageFile],
    cf_matches: &HashMap<String, CfResolved>,
    selected_paths: &HashSet<String>,
    verify_instance: &impl Fn() -> Result<(), String>,
) -> Result<ExportResult, String> {
    let out_path = export_dir.join(format!("{}.zip", safe_name));
    let mut linked = 0usize;
    let mut bundled = 0usize;
    let mut warnings = Vec::new();
    let mut manifest_files = Vec::new();
    let mut bundled_paths = HashSet::new();
    let mut linked_paths = HashSet::new();
    let mut seen_cf_files = HashSet::new();

    for item in package_files {
        if let Some(cf) = cf_matches
            .get(&item.rel)
            .filter(|cf| {
                curseforge_link_preserves_path(&item.rel, cf)
                    && curseforge_link_uses_same_path(inst_dir, item)
            })
        {
            if seen_cf_files.insert(cf.file_id) {
                manifest_files.push(serde_json::json!({
                    "projectID": cf.project_id,
                    "fileID": cf.file_id,
                    "required": true,
                }));
                linked += 1;
                linked_paths.insert(item.rel.clone());
            } else {
                bundled_paths.insert(item.rel.clone());
                bundled += 1;
            }
        } else {
            bundled_paths.insert(item.rel.clone());
            bundled += 1;
        }
    }

    if package_files.len() > 0 && linked == 0 {
        warnings
            .push("All package files were bundled to preserve their names or because no usable CurseForge links were available".to_string());
    } else if bundled > 0 {
        warnings.push(format!(
            "{} files were bundled to preserve their names or because no usable CurseForge links were available",
            bundled
        ));
    }

    let mut mod_loaders = Vec::new();
    if loader_type != "vanilla" {
        let export_loader_version = export_loader_version(loader_type, mc_version, loader_version);
        crate::modpack::validate_declared_loader_version(loader_type, &export_loader_version)?;
        mod_loaders.push(serde_json::json!({
            "id": format!("{}-{}", cf_loader_key(loader_type), export_loader_version),
            "primary": true,
        }));
    }

    let mut manifest = serde_json::json!({
        "minecraft": {
            "version": mc_version,
            "modLoaders": mod_loaders,
        },
        "manifestType": "minecraftModpack",
        "manifestVersion": 1,
        "name": pack_name,
        "version": pack_version,
        "author": "oaoi",
        "files": manifest_files,
        "overrides": "overrides",
    });
    if let Some(memory_mb) = pack_memory {
        manifest["recommendedMemory"] = serde_json::json!(memory_mb);
    }

    verify_instance()?;
    let (out_path, override_count) = write_zip(&out_path, |zip| {
        write_json_file(zip, "manifest.json", &manifest)?;
        let count = write_standard_overrides(zip, inst_dir, &bundled_paths, selected_paths, &linked_paths)?;
        verify_instance()?;
        Ok(count)
    })?;

    Ok(ExportResult {
        path: out_path.to_string_lossy().to_string(),
        format: "curseforge".to_string(),
        total_files: linked + override_count,
        linked_files: linked,
        bundled_files: override_count,
        warnings,
    })
}

fn curseforge_link_preserves_path(rel: &str, resolved: &CfResolved) -> bool {
    let Some((_, file_name)) = rel.split_once('/') else {
        return false;
    };
    // CF 清单只存平台 ID，重新导入的类别目录和原始文件名必须同时匹配。
    resolved.class_id.is_some()
        && resolved.class_id == expected_curseforge_class_id(rel)
        && resolved.file_name.as_deref() == Some(file_name)
}

fn curseforge_link_uses_same_path(inst_dir: &Path, item: &PackageFile) -> bool {
    let Some((directory, file_name)) = item.rel.split_once('/') else { return false; };
    let canonical_category = directory.to_ascii_lowercase();
    if canonical_category == directory {
        return true;
    }
    // CurseForge 只按类别重建目录。只有大小写别名实际指向同一文件时才能省略覆盖项。
    let platform_path = inst_dir.join(canonical_category).join(file_name);
    crate::downloader::fs::ensure_managed_path_safe(&platform_path).is_ok()
        && platform_path.canonicalize().is_ok_and(|platform| {
            item.path.canonicalize().is_ok_and(|actual| actual == platform)
        })
}

fn collect_package_paths(
    inst_dir: &Path,
    selected_paths: &HashSet<String>,
) -> Result<Vec<PackageFile>, String> {
    let mut out = HashMap::new();
    for selected in selected_paths {
        let (sub, child) = selected.split_once('/').map_or((selected.as_str(), None), |(sub, file)| {
            (sub, Some(file))
        });
        if curseforge_content_class_id(sub).is_none() {
            continue;
        }
        let path = safe_join(inst_dir, selected)?;
        if let Some(child) = child {
            // 包清单只引用资源根的直属文件，更深路径仍由所选覆盖项打包。
            if !child.contains('/') {
                add_selected_package_file(inst_dir, sub, path, &mut out)?;
            }
            continue;
        }
        if !export_entry_metadata(inst_dir, &path)?.is_some_and(|metadata| metadata.is_dir()) {
            continue;
        }
        for entry in std::fs::read_dir(path).map_err(|error| error.to_string())? {
            add_selected_package_file(
                inst_dir, sub, entry.map_err(|error| error.to_string())?.path(), &mut out,
            )?;
        }
    }
    let mut out = out.into_values().collect::<Vec<_>>();
    out.sort_by(|a, b| a.rel.to_lowercase().cmp(&b.rel.to_lowercase()).then_with(|| a.rel.cmp(&b.rel)));
    Ok(out)
}

fn hold_package_files_for_export(
    inst_dir: &Path,
    package_files: &[PackageFile],
) -> Result<Vec<File>, String> {
    // 平台文件核验后持有句柄直至 ZIP 发布，确保引用匹配所选内容。
    package_files
        .iter()
        .map(|item| {
            checked_export_metadata(inst_dir, &item.path)?;
            crate::downloader::fs::open_stable_read(&item.path)
                .map_err(|error| format!("无法固定待导出文件 {}: {error}", item.rel))
        })
        .collect()
}

fn add_selected_package_file(
    inst_dir: &Path,
    directory: &str,
    path: PathBuf,
    out: &mut HashMap<String, PackageFile>,
) -> Result<(), String> {
    if !export_entry_metadata(inst_dir, &path)?.is_some_and(|metadata| metadata.is_file())
        || should_skip_package_file(&path)
        || is_exported_modpack_file(&path)?
    {
        return Ok(());
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Invalid file name".to_string())?;
    let file_name = safe_path_name(file_name, "file name")?;
    let rel = format!("{directory}/{file_name}");
    out.entry(rel.clone()).or_insert(PackageFile { rel, path });
    Ok(())
}

fn actual_export_relative_path(inst_dir: &Path, rel: &str) -> Result<Option<String>, String> {
    let path = safe_join(inst_dir, rel)?;
    if export_entry_metadata(inst_dir, &path)?.is_none() {
        return Ok(None);
    }
    let root = inst_dir.canonicalize().map_err(|error| error.to_string())?;
    let path = path.canonicalize().map_err(|error| error.to_string())?;
    let relative = path.strip_prefix(root).map_err(|error| error.to_string())?;
    relative.to_str()
        .ok_or_else(|| "导出路径无法转换为文本".to_string())
        .and_then(safe_relative_path)
        .map(Some)
}

fn collect_mrpack_candidates_with_cache(
    app_handle: &tauri::AppHandle,
    name: &str,
    package_paths: Vec<PackageFile>,
    cached: &HashMap<String, MrpackDownloadCacheEntry>,
) -> Result<(Vec<FileCandidate>, HashMap<String, MrResolved>), String> {
    let total = package_paths.len().max(1);
    let mut out = Vec::new();
    let mut matches = HashMap::new();
    let mut needs_hash = Vec::new();

    for (index, package) in package_paths.into_iter().enumerate() {
        let progress = 5 + ((index + 1) * 15 / total);
        emit_export_progress(
            app_handle,
            name,
            "scan",
            progress,
            100,
            &format!("Reading cached file links... {}/{}", index + 1, total),
        );
        crate::downloader::fs::ensure_managed_path_safe(&package.path)?;
        let metadata = std::fs::metadata(&package.path).map_err(|e| e.to_string())?;
        let size = metadata.len();
        let modified_ms = metadata
            .modified()
            .ok()
            .map(system_time_ms)
            .unwrap_or_default();
        if let Some(candidate) = cached_mrpack_candidate(&package, cached, size, modified_ms)? {
            if let Some(entry) = cached.get(&package.rel) {
                matches.insert(
                    candidate.sha1.clone(),
                    MrResolved {
                        downloads: entry.downloads.clone(),
                    },
                );
            }
            out.push(candidate);
        } else {
            needs_hash.push(package);
        }
    }

    let hashed = hash_package_paths(app_handle, name, needs_hash)?;
    for item in hashed {
        if let Some(entry) = cached.get(&item.rel) {
            if entry.size == item.size
                && entry.sha1.eq_ignore_ascii_case(&item.sha1)
                && !entry.downloads.is_empty()
            {
                matches.insert(
                    item.sha1.clone(),
                    MrResolved {
                        downloads: entry.downloads.clone(),
                    },
                );
            }
        }
        out.push(item);
    }
    out.sort_by(|a, b| a.rel.to_lowercase().cmp(&b.rel.to_lowercase()));
    Ok((out, matches))
}

fn cached_mrpack_candidate(
    package: &PackageFile,
    cached: &HashMap<String, MrpackDownloadCacheEntry>,
    size: u64,
    modified_ms: u64,
) -> Result<Option<FileCandidate>, String> {
    let Some(entry) = cached.get(&package.rel) else {
        return Ok(None);
    };
    if entry.size != size || entry.modified_ms != modified_ms || entry.downloads.is_empty() {
        return Ok(None);
    }
    let sha512 = match entry.sha512.clone() {
        Some(value) => value,
        None => hash_sha512_file(&package.path)?,
    };
    Ok(Some(FileCandidate {
        rel: package.rel.clone(),
        size,
        sha1: entry.sha1.clone(),
        sha512,
        cf_fingerprint: entry.fingerprint.unwrap_or_default(),
    }))
}

fn system_time_ms(value: SystemTime) -> u64 {
    value
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

fn hash_sha512_file(path: &Path) -> Result<String, String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut sha512 = Sha512::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let read = file.read(&mut buf).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        sha512.update(&buf[..read]);
    }
    Ok(format!("{:x}", sha512.finalize()))
}

fn hash_sha1_file(path: &Path) -> Result<String, String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut sha1 = sha1_smol::Sha1::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let read = file.read(&mut buf).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        sha1.update(&buf[..read]);
    }
    Ok(sha1.digest().to_string())
}

fn cached_curseforge_content_matches(
    path: &Path,
    cached: &CachedModFile,
    actual_size: u64,
) -> Result<bool, String> {
    if cached.size != actual_size {
        return Ok(false);
    }
    let Some(expected_sha1) = cached.sha1.as_deref() else {
        return Ok(false);
    };
    let actual_sha1 = hash_sha1_file(path)?;
    Ok(expected_sha1.eq_ignore_ascii_case(&actual_sha1))
}

fn hash_package_paths(
    app_handle: &tauri::AppHandle,
    name: &str,
    package_paths: Vec<PackageFile>,
) -> Result<Vec<FileCandidate>, String> {
    let total = package_paths.len().max(1);
    let mut out = Vec::new();
    for (index, package) in package_paths.into_iter().enumerate() {
        let rel = package.rel;
        let file_name = rel.rsplit('/').next().unwrap_or(&rel);
        let progress = 5 + ((index + 1) * 15 / total);
        emit_export_progress(
            app_handle,
            name,
            "scan",
            progress,
            100,
            &format!(
                "Scanning selected files... {}/{} ({})",
                index + 1,
                total,
                file_name
            ),
        );
        let (sha1, sha512, fingerprint, size) = hash_package_file(&package.path)?;
        out.push(FileCandidate {
            rel,
            size,
            sha1,
            sha512,
            cf_fingerprint: fingerprint,
        });
    }
    out.sort_by(|a, b| a.rel.to_lowercase().cmp(&b.rel.to_lowercase()));
    Ok(out)
}

fn load_cached_curseforge_matches(
    game_root: &Path,
    instance_name: &str,
    candidates: &[FileCandidate],
) -> HashMap<String, CfResolved> {
    let candidate_hashes: HashSet<&str> = candidates
        .iter()
        .filter(|item| item.rel.split_once('/').is_some_and(|(root, _)| root.eq_ignore_ascii_case("mods")))
        .map(|item| item.sha1.as_str())
        .collect();
    if candidate_hashes.is_empty() {
        return HashMap::new();
    }
    let mut out: HashMap<String, CfResolved> = HashMap::new();

    for file in load_export_mod_files(game_root, instance_name) {
        let rel = file.rel.replace('\\', "/");
        if !rel.split_once('/').is_some_and(|(root, _)| root.eq_ignore_ascii_case("mods")) {
            continue;
        }
        let Some(source_sha1) = file
            .sha1
            .as_deref()
            .map(str::to_ascii_lowercase)
            .filter(|sha1| candidate_hashes.contains(sha1.as_str()))
        else {
            continue;
        };
        let (Some(project_id), Some(file_id)) =
            (file.curseforge_project_id, file.curseforge_file_id)
        else {
            continue;
        };
        // .mrpack 用 SHA-1 识别来源，清单使用实际文件名。
        let downloads = file.mrpack_downloads;
        if out
            .get(&source_sha1)
            .is_some_and(|existing| has_mrpack_download(&existing.downloads))
        {
            continue;
        }
        out.insert(
            source_sha1,
            CfResolved {
                project_id,
                file_id,
                // 更新缓存中的 file_name 是本地名称，不能当成平台下载后的名称。
                file_name: None,
                class_id: None,
                downloads,
            },
        );
    }

    out
}

fn extend_verified_curseforge_matches_for_mrpack(
    game_root: &Path,
    instance_name: &str,
    candidates: &[FileCandidate],
    out: &mut HashMap<String, CfResolved>,
    warnings: &mut Vec<String>,
) {
    if candidates.is_empty() {
        return;
    }
    let candidate_hashes: HashSet<&str> =
        candidates.iter().map(|item| item.sha1.as_str()).collect();
    for source in optional_curseforge_sources(game_root, instance_name, warnings)
        .into_values()
        .flatten()
    {
        if candidate_hashes.contains(source.sha1.as_str())
            && !out
                .get(&source.sha1)
                .is_some_and(|file| has_mrpack_download(&file.downloads))
        {
            out.insert(source.sha1.clone(), source.into());
        }
    }
}

fn optional_curseforge_sources(
    game_root: &Path,
    name: &str,
    warnings: &mut Vec<String>,
) -> std::collections::BTreeMap<String, Vec<CurseForgeFileSource>> {
    match load_verified_curseforge_sources(game_root, name) {
        Ok(sources) => sources,
        Err(error) => {
            warnings.push(format!("CurseForge 来源缓存不可用，已跳过此缓存: {error}"));
            Default::default()
        }
    }
}

fn load_cached_curseforge_matches_for_packages(
    game_root: &Path,
    instance_name: &str,
    package_files: &[PackageFile],
    warnings: &mut Vec<String>,
) -> Result<HashMap<String, CfResolved>, String> {
    if package_files.is_empty() {
        return Ok(HashMap::new());
    }
    let instance_dir = version_dir(game_root, instance_name);
    let by_rel: HashMap<String, &PackageFile> = package_files
        .iter()
        .map(|item| (item.rel.replace('\\', "/"), item))
        .collect();
    let mut out = HashMap::new();
    let mut verified = HashMap::<String, Vec<CurseForgeFileSource>>::new();
    for (relative, sources) in optional_curseforge_sources(game_root, instance_name, warnings) {
        // 缓存路径可能记录了 Windows 大小写别名。通过磁盘解析取得实际拼写，和选中路径对照。
        if let Ok(Some(actual_relative)) = actual_export_relative_path(&instance_dir, &relative) {
            let entries = verified.entry(actual_relative).or_default();
            for source in sources {
                if !entries.contains(&source) {
                    entries.push(source);
                }
            }
        }
    }
    for package in package_files {
        let Some(sources) = verified.get(&package.rel) else {
            continue;
        };
        let actual_sha1 = hash_sha1_file(&package.path)?;
        let mut candidates = sources.iter().filter(|source| {
            source.sha1.eq_ignore_ascii_case(&actual_sha1)
                && package
                    .rel
                    .split_once('/')
                    .is_some_and(|(_, name)| name == source.file_name)
        });
        if let Some(source) = candidates.next() {
            // CF 清单必须能重建原路径；同一摘要对应多个平台文件时继续走线上核对。
            if candidates.next().is_none() {
                out.insert(package.rel.clone(), source.clone().into());
            }
        }
    }

    for file in load_export_mod_files(game_root, instance_name) {
        let Ok(Some(rel)) = actual_export_relative_path(&instance_dir, &file.rel) else {
            continue;
        };
        let Some(package) = by_rel.get(&rel) else {
            continue;
        };
        if out.contains_key(&package.rel) {
            continue;
        }
        let (Some(project_id), Some(file_id)) =
            (file.curseforge_project_id, file.curseforge_file_id)
        else {
            continue;
        };
        crate::downloader::fs::ensure_managed_path_safe(&package.path)?;
        let metadata = std::fs::metadata(&package.path).map_err(|err| err.to_string())?;
        if !cached_curseforge_content_matches(&package.path, &file, metadata.len())? {
            continue;
        }
        // 缓存记录来自 CurseForge 的 CDN 路径时，可由文件 ID 和公开平台域名恢复原名。
        let file_name = (file.mrpack_source.as_deref() == Some("curseforge"))
            .then(|| {
                file.mrpack_downloads
                    .iter()
                    .find_map(|url| curseforge_cached_file_name(url, file_id))
            })
            .flatten();
        out.insert(
            package.rel.clone(),
            CfResolved {
                project_id,
                file_id,
                file_name,
                class_id: None,
                downloads: file.mrpack_downloads,
            },
        );
    }

    Ok(out)
}

fn curseforge_cached_file_name(url: &str, file_id: u32) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if url.scheme() != "https"
        || !matches!(
            url.host_str(),
            Some("edge.forgecdn.net" | "mediafilez.forgecdn.net" | "media.forgecdn.net")
        )
    {
        return None;
    }
    let prefix = format!("/files/{}/{}/", file_id / 1000, file_id % 1000);
    let raw = url.path().strip_prefix(&prefix)?;
    let decoded = urlencoding::decode(raw).ok()?;
    safe_path_name(&decoded, "CurseForge 文件名").ok()
}

fn recover_selected_export_content(
    game_root: &Path,
    name: &str,
    inst_dir: &Path,
    include_paths: &HashSet<String>,
) -> Result<Option<String>, String> {
    let roots: HashSet<_> = include_paths
        .iter()
        .filter_map(|path| path.split('/').next())
        .filter(|root| curseforge_content_class_id(root).is_some())
        .map(str::to_ascii_lowercase)
        .collect();
    if roots.is_empty() {
        return Ok(None);
    }
    // 只导出材质或光影时，已确认只涉及 Mod 的事务留给 Mod 操作处理。
    let unaffected = || {
        !roots.contains("mods")
            && pending_mod_export_directories(game_root, name)
                .is_ok_and(|dirs| !dirs.iter().any(|dir| roots.contains(*dir)))
    };
    if unaffected() {
        return Ok(None);
    }
    match recover_mod_update_transaction_for_read(game_root, name, &inst_dir.join("mods"), true) {
        Ok(recovery) => Ok(recovery.source_warning),
        Err(_) if unaffected() => Ok(None),
        Err(error) => Err(error),
    }
}

fn get_modpack_export_items_blocking(
    game_dir: &str,
    name: &str,
    expected_instance_identity: &str,
) -> Result<ExportPreview, String> {
    let safe_name = safe_path_name(name, "version name")?;
    let mutation_lock = crate::mod_manager::mod_mutation_lock(game_dir, &safe_name)?;
    let _mutation_guard = mutation_lock
        .lock()
        .map_err(|_| "Mod 文件事务锁已损坏".to_string())?;
    let game_root = resolve_game_dir(game_dir);
    let inst_dir = version_dir(&game_root, &safe_name);
    require_published_instance_token(&inst_dir, expected_instance_identity)?;
    let mut warnings = Vec::new();
    let blocked_dirs = match recover_mod_update_transaction_for_read(
        &game_root, &safe_name, &inst_dir.join("mods"), false,
    ) {
        Ok(recovery) => {
            warnings.extend(recovery.source_warning);
            HashSet::new()
        }
        Err(error) => {
            // 日志无法读取时无法确定受影响的内容目录，配置和存档仍可导出。
            let mut dirs = pending_mod_export_directories(&game_root, &safe_name)
                .unwrap_or_else(|_| HashSet::from(["mods", "resourcepacks", "shaderpacks"]));
            dirs.insert("mods");
            let labels = ["mods", "resourcepacks", "shaderpacks"]
                .into_iter()
                .filter(|dir| dirs.contains(dir))
                .map(export_label)
                .collect::<Vec<_>>()
                .join("、");
            warnings.push(format!("{labels}暂不可导出，Mod 事务恢复失败：{error}"));
            dirs
        }
    };
    require_instance_directory_token(&inst_dir, expected_instance_identity)?;

    let mut out = Vec::new();
    for entry in std::fs::read_dir(&inst_dir).map_err(|e| e.to_string())? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!("部分实例目录项无法读取：{error}"));
                continue;
            }
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|v| v.to_str()) else { continue };
        if should_hide_export_root_item(name) || blocked_dirs.contains(name.to_ascii_lowercase().as_str()) {
            continue;
        }
        match preview_export_root(&inst_dir, &path, name, &mut warnings) {
            Ok(Some(item)) => out.push(item),
            Ok(None) => {}
            Err(error) => warnings.push(format!("已跳过无法完整读取的导出项 {name}：{error}")),
        }
    }

    let blocked = known_mrpack_blocked_paths(&game_root, &safe_name, &inst_dir, &out, &mut warnings);
    for item in &mut out {
        if let Some(paths) = blocked.get(&item.path) {
            item.mrpack_blocked_paths = paths.clone();
        }
    }
    out.sort_by(|a, b| {
        let ka = export_sort_key(&a.path);
        let kb = export_sort_key(&b.path);
        ka.cmp(&kb)
            .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
    });
    require_instance_directory_token(&inst_dir, expected_instance_identity)?;
    Ok(ExportPreview { items: out, warnings })
}

fn preview_export_root(
    inst_dir: &Path,
    path: &Path,
    name: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<ExportItem>, String> {
    let Ok(safe) = safe_path_name(name, "export item") else { return Ok(None) };
    let Some(metadata) = export_entry_metadata(inst_dir, path)? else { return Ok(None) };
    let (kind, size, count) = if metadata.is_dir() {
        let (size, count) = dir_stats(inst_dir, path, warnings)?;
        ("folder", size, count)
    } else if metadata.is_file() && should_include_export_root_file(&safe) {
        ("file", metadata.len(), 1)
    } else { return Ok(None) };
    Ok((count > 0).then(|| ExportItem {
        label: export_label(&safe).to_string(), default_checked: default_export_checked(&safe), path: safe,
        kind: kind.to_string(), size, count, mrpack_blocked_paths: Vec::new(),
    }))
}

#[cfg(test)]
fn require_instance_token_for_test(inst_dir: &Path) -> String {
    crate::mod_update::instance_directory_token(inst_dir).unwrap().unwrap()
}

fn known_mrpack_blocked_paths(
    game_root: &Path,
    name: &str,
    instance_dir: &Path,
    items: &[ExportItem],
    preview_warnings: &mut Vec<String>,
) -> HashMap<String, Vec<String>> {
    let selected = items.iter()
        .filter(|item| item.kind == "folder" && curseforge_content_class_id(&item.path).is_some())
        .map(|item| item.path.clone())
        .collect::<HashSet<_>>();
    if selected.is_empty() {
        return HashMap::new();
    }
    let mut warnings = Vec::new();
    let sources = optional_curseforge_sources(game_root, name, &mut warnings);
    for warning in warnings {
        eprintln!("[modpack-export] {warning}");
    }
    let mut source_status = HashMap::<String, bool>::new();
    let mut locations = HashSet::new();
    for (relative, entries) in sources {
        if let Ok(Some(path)) = actual_export_relative_path(instance_dir, &relative) {
            locations.insert(path);
        }
        for entry in entries {
            *source_status.entry(entry.sha1).or_default() |= has_mrpack_download(&entry.downloads);
        }
    }
    for file in load_export_mod_files(game_root, name) {
        let (Some(sha1), Some(_), Some(_)) =
            (file.sha1, file.curseforge_project_id, file.curseforge_file_id)
        else {
            continue;
        };
        if let Ok(Some(path)) = actual_export_relative_path(instance_dir, &file.rel) {
            locations.insert(path);
        }
        *source_status.entry(sha1.to_ascii_lowercase()).or_default() |=
            has_mrpack_download(&file.mrpack_downloads);
    }
    if !source_status.values().any(|allowed| !allowed) {
        return HashMap::new();
    }
    let mut packages = Vec::new();
    for root in selected {
        match collect_package_paths(instance_dir, &HashSet::from([root.clone()])) {
            Ok(files) => packages.extend(files),
            Err(error) => preview_warnings.push(format!("{root} 的来源限制预检未完成：{error}")),
        }
    }
    if let Ok((runtime, _)) = load_mod_runtime_snapshot(game_root, name) {
        if let (Ok(mc), Ok((loader, _))) = (
            export_minecraft_version(&runtime.json),
            resolve_export_loader(&runtime.json, name),
        ) {
            for source in load_cached_mrpack_downloads(
                game_root, name, &mc, &loader,
                packages.iter().map(|file| (file.rel.as_str(), file.path.as_path())),
            ).into_values() {
                if let Some(allowed) = source_status.get_mut(&source.sha1) {
                    *allowed |= has_mrpack_download(&source.downloads);
                }
            }
        }
    }
    let mut blocked = HashMap::<String, Vec<String>>::new();
    for package in packages {
        if !locations.contains(&package.rel) {
            continue;
        }
        let Ok(sha1) = hash_sha1_file(&package.path) else { continue; };
        if source_status.get(&sha1) == Some(&false) {
            if let Some((root, _)) = package.rel.split_once('/') {
                blocked.entry(root.to_string()).or_default().push(package.rel);
            }
        }
    }
    blocked
}

fn normalize_selected_paths(paths: Vec<String>) -> Result<HashSet<String>, String> {
    let mut out = HashSet::new();
    for raw in paths {
        let path = raw.replace('\\', "/");
        if path.is_empty() {
            continue;
        }
        // 勾选项来自磁盘列表，名称中的空白必须保持原样。
        let normalized = safe_relative_path(&path)?;
        if should_skip_override_path(Path::new(&normalized))
            || should_hide_export_root_item(
                normalized
                    .split('/')
                    .next()
                    .ok_or_else(|| "Invalid export path".to_string())?,
            )
        {
            continue;
        }
        out.insert(normalized);
    }
    Ok(out)
}

fn safe_relative_path(value: &str) -> Result<String, String> {
    let mut parts = Vec::new();
    for component in Path::new(value).components() {
        match component {
            std::path::Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| format!("Invalid export path: {}", value))?;
                safe_path_name(text, "export path")?;
                parts.push(text.to_string());
            }
            std::path::Component::CurDir => {}
            _ => return Err(format!("Invalid export path: {}", value)),
        }
    }
    if parts.is_empty() {
        return Err("Export path cannot be empty".to_string());
    }
    Ok(parts.join("/"))
}

fn dir_stats(inst_dir: &Path, dir: &Path, warnings: &mut Vec<String>) -> Result<(u64, usize), String> {
    let mut size = 0u64;
    let mut count = 0usize;
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!("暂无法读取 {} 中的一个导出文件：{error}", dir.display()));
                continue;
            }
        };
        let path = entry.path();
        let metadata = match export_entry_metadata(inst_dir, &path) {
            Ok(Some(metadata)) => metadata,
            Ok(None) => continue,
            Err(error) => {
                let label = path.strip_prefix(inst_dir).unwrap_or(&path).display();
                warnings.push(format!("暂无法核对导出项 {label}：{error}"));
                continue;
            }
        };
        let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
        if should_skip_override_file(name) {
            continue;
        }
        if metadata.is_dir() {
            let (sub_size, sub_count) = dir_stats(inst_dir, &path, warnings)?;
            size += sub_size;
            count += sub_count;
        } else if metadata.is_file() {
            match is_exported_modpack_file(&path) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    let label = path.strip_prefix(inst_dir).unwrap_or(&path).display();
                    warnings.push(format!("暂无法核对压缩包 {label}，导出时将重新检查：{error}"));
                }
            }
            size += metadata.len();
            count += 1;
        }
    }
    Ok((size, count))
}

fn should_hide_export_root_item(name: &str) -> bool {
    let lower = name.to_lowercase();
    should_skip_override_file(name)
        || lower.ends_with("-natives")
        || lower.ends_with(".jar")
        || lower.ends_with(".json")
        || matches!(
            lower.as_str(),
            "launch_output.log"
                | "logs"
                | "crash-reports"
                | "screenshots"
                | "natives"
                | "libraries"
                | "assets"
                | "runtime"
                | "versions"
                | "downloads"
                | "pcl"
                | "usercache.json"
                | "usernamecache.json"
                | "launcher_profiles.json"
        )
}

fn should_include_export_root_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    matches!(
        lower.as_str(),
        "options.txt"
            | "optionsof.txt"
            | "optionsshaders.txt"
            | "servers.dat"
            | "servers.dat_old"
            | "resourcepacks.txt"
    )
}

fn default_export_checked(path: &str) -> bool {
    !matches!(path.to_lowercase().as_str(), "saves" | "servers.dat_old")
}

fn export_label(path: &str) -> &str {
    match path.to_lowercase().as_str() {
        "mods" => "Mod",
        "resourcepacks" => "材质包",
        "shaderpacks" => "光影包",
        "config" => "配置文件",
        "defaultconfigs" => "默认配置",
        "kubejs" => "KubeJS 脚本",
        "patchouli_books" => "帕秋莉书籍",
        "scripts" => "脚本",
        "fancymenu" => "FancyMenu",
        "saves" => "存档",
        "options.txt" => "游戏设置",
        "optionsof.txt" => "OptiFine 设置",
        "optionsshaders.txt" => "光影设置",
        "servers.dat" => "服务器列表",
        "servers.dat_old" => "服务器列表备份",
        "resourcepacks.txt" => "材质包启用列表",
        _ => path,
    }
}

fn export_sort_key(path: &str) -> usize {
    match path.to_lowercase().as_str() {
        "mods" => 0,
        "resourcepacks" => 1,
        "shaderpacks" => 2,
        "config" => 3,
        "defaultconfigs" => 4,
        "kubejs" => 5,
        "patchouli_books" => 6,
        "scripts" => 7,
        "fancymenu" => 8,
        "options.txt" => 20,
        "optionsof.txt" => 21,
        "optionsshaders.txt" => 22,
        "servers.dat" => 23,
        "saves" => 80,
        _ => 50,
    }
}

fn should_skip_package_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("")
        .to_lowercase();
    if should_skip_override_file(&name) {
        return true;
    }
    !(name.ends_with(".jar") || name.ends_with(".zip"))
}

fn hash_package_file(path: &Path) -> Result<(String, String, u32, u64), String> {
    hash_update_candidate_with_cancel(path, None)
}

pub(crate) fn hash_update_candidate_with_cancel(
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(String, String, u32, u64), String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 128 * 1024];
    let mut size = 0u64;
    let mut normalized_size = 0u64;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err("用户取消下载".to_string());
        }
        let read = file.read(&mut buf).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        size += read as u64;
        let chunk = &buf[..read];
        normalized_size = normalized_size.saturating_add(
            chunk
                .iter()
                .filter(|byte| !is_curseforge_whitespace(**byte))
                .count() as u64,
        );
    }

    // Murmur2 依赖过滤后的总长度，先计数再分块计算。
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut sha1 = sha1_smol::Sha1::new();
    let mut sha512 = Sha512::new();
    let mut fingerprint_hasher = CurseForgeMurmur2::new(normalized_size);
    let mut verified_size = 0u64;
    let mut verified_normalized_size = 0u64;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err("用户取消下载".to_string());
        }
        let read = file.read(&mut buf).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        let chunk = &buf[..read];
        verified_size = verified_size.saturating_add(read as u64);
        verified_normalized_size = verified_normalized_size.saturating_add(
            chunk
                .iter()
                .filter(|byte| !is_curseforge_whitespace(**byte))
                .count() as u64,
        );
        sha1.update(chunk);
        sha512.update(chunk);
        fingerprint_hasher.update_filtered(chunk);
    }
    if verified_size != size || verified_normalized_size != normalized_size {
        return Err(format!("计算文件指纹时内容发生变化: {}", path.display()));
    }
    let fingerprint = fingerprint_hasher.finish();
    Ok((
        sha1.digest().to_string(),
        format!("{:x}", sha512.finalize()),
        fingerprint,
        verified_size,
    ))
}

pub(crate) fn hash_update_candidate(path: &Path) -> Result<(String, String, u32, u64), String> {
    hash_package_file(path)
}

fn lookup_modrinth_hashes(
    http: &reqwest::blocking::Client,
    candidates: &[FileCandidate],
) -> HashMap<String, MrResolved> {
    let mut out = HashMap::new();
    let hashes: Vec<String> = candidates.iter().map(|item| item.sha1.clone()).collect();
    for chunk in hashes.chunks(100) {
        let body = serde_json::json!({
            "hashes": chunk,
            "algorithm": "sha1",
        });
        for url in export_api_candidates(MODRINTH_VERSION_FILES_API) {
            let Some(json) = post_export_api_json(http, &url, &body) else {
                continue;
            };
            let Some(map) = json.as_object() else {
                continue;
            };
            for (hash, version) in map {
                let entry = out.entry(hash.clone()).or_insert_with(|| MrResolved {
                    downloads: Vec::new(),
                });
                if let Some(files) = version["files"].as_array() {
                    for file in files {
                        if file["hashes"]["sha1"].as_str() == Some(hash.as_str()) {
                            if let Some(url) = file["url"].as_str() {
                                push_unique_url(&mut entry.downloads, url.to_string());
                            }
                        }
                    }
                }
            }
            out.retain(|_, resolved| !resolved.downloads.is_empty());
            if chunk.iter().all(|hash| {
                out.get(hash)
                    .is_some_and(|matched| has_mrpack_download(&matched.downloads))
            }) {
                break;
            }
        }
    }
    out
}

fn export_api_candidates(official_url: &str) -> Vec<String> {
    let mirror_url = official_url
        .replace(
            "https://api.modrinth.com",
            "https://mod.mcimirror.top/modrinth",
        )
        .replace(
            "https://api.curseforge.com",
            "https://mod.mcimirror.top/curseforge",
        );
    if mirror_url == official_url {
        return vec![official_url.to_string()];
    }
    vec![mirror_url, official_url.to_string()]
}

fn post_export_api_json(
    http: &reqwest::blocking::Client,
    url: &str,
    body: &serde_json::Value,
) -> Option<serde_json::Value> {
    let mut request = http
        .post(url)
        .header("Accept", "application/json")
        .json(body);
    if url.starts_with("https://api.curseforge.com/") {
        request = request.header("x-api-key", &cf_api_key());
    }
    let response = request.send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().ok()
}

#[derive(Clone, Copy)]
enum CurseForgeExportLookup {
    Downloads,
    Manifest,
}

impl CurseForgeExportLookup {
    fn has_match(self, file: &FileCandidate, matches: &[CfResolved]) -> bool {
        match self {
            Self::Downloads => curseforge_match_for_mrpack(&file.rel, matches)
                .is_some_and(|matched| has_mrpack_download(&matched.downloads)),
            Self::Manifest => matches.iter()
                .any(|matched| curseforge_link_preserves_path(&file.rel, matched)),
        }
    }
}

fn lookup_curseforge_fingerprints(
    http: &reqwest::blocking::Client,
    candidates: &[FileCandidate],
    lookup: CurseForgeExportLookup,
) -> HashMap<String, Vec<CfResolved>> {
    lookup_curseforge_fingerprints_with(
        candidates, lookup,
        |url, body| post_export_api_json(http, url, body),
        |projects| lookup_curseforge_project_classes(http, projects),
    )
}

fn lookup_curseforge_fingerprints_with(
    candidates: &[FileCandidate],
    lookup: CurseForgeExportLookup,
    mut fetch_matches: impl FnMut(&str, &serde_json::Value) -> Option<serde_json::Value>,
    mut fetch_classes: impl FnMut(&HashSet<u32>) -> HashMap<u32, u64>,
) -> HashMap<String, Vec<CfResolved>> {
    let mut by_fingerprint = HashMap::<u32, Vec<&FileCandidate>>::new();
    for file in candidates {
        by_fingerprint.entry(file.cf_fingerprint).or_default().push(file);
    }
    let mut fingerprints = by_fingerprint.keys().copied().collect::<Vec<_>>();
    fingerprints.sort_unstable();

    let mut matches_by_sha = HashMap::<String, Vec<CfResolved>>::new();
    let mut classes = HashMap::new();
    for chunk in fingerprints.chunks(1000) {
        let mut pending = chunk.to_vec();
        for url in export_api_candidates(CURSEFORGE_FINGERPRINTS_API) {
            let body = serde_json::json!({ "fingerprints": &pending });
            let Some(response) = fetch_matches(&url, &body) else {
                continue;
            };
            let Some(matches) = response["data"]["exactMatches"].as_array() else {
                continue;
            };
            let local_shas = pending.iter().flat_map(|fingerprint| &by_fingerprint[fingerprint])
                .map(|file| file.sha1.as_str()).collect::<HashSet<_>>();
            let mut projects = HashSet::new();
            for item in matches {
                let file = &item["file"];
                // 只有与本地文件摘要吻合的同身份记录可以补齐字段。
                let Some(sha) = sha1_from_cf_hashes(&file["hashes"])
                    .filter(|sha| local_shas.contains(sha.as_str()))
                else {
                    continue;
                };
                let Some((project_id, file_id)) =
                    crate::modpack_sources::curseforge_fingerprint_file_ids(item)
                else {
                    continue;
                };
                if !classes.contains_key(&project_id) {
                    projects.insert(project_id);
                }
                let file_name = file["fileName"].as_str().filter(|name| !name.is_empty());
                let direct_url = file["downloadUrl"].as_str().unwrap_or("");
                let downloads = curseforge_download_candidates(
                    u64::from(file_id), file_name.unwrap_or(""), direct_url,
                );
                let files = matches_by_sha.entry(sha).or_default();
                let existing = files.iter_mut().find(|candidate| {
                    candidate.project_id == project_id && candidate.file_id == file_id
                });
                if let Some(existing) = existing {
                    if let Some(file_name) = file_name {
                        if existing.file_name.is_none() || url == CURSEFORGE_FINGERPRINTS_API {
                            existing.file_name = Some(file_name.to_string());
                        }
                    }
                    for url in downloads {
                        push_unique_url(&mut existing.downloads, url);
                    }
                } else {
                    files.push(CfResolved {
                        project_id,
                        file_id,
                        file_name: file_name.map(str::to_string),
                        class_id: None,
                        downloads,
                    });
                }
            }
            if !projects.is_empty() {
                classes.extend(fetch_classes(&projects));
            }
            for sha in local_shas {
                if let Some(files) = matches_by_sha.get_mut(sha) {
                    for file in files {
                        file.class_id = classes.get(&file.project_id).copied();
                    }
                }
            }

            // 同摘要可能对应多个文件名和类别，逐个按实际导出需求核对再决定是否回退。
            pending.retain(|fingerprint| by_fingerprint[fingerprint].iter().any(|file| {
                !matches_by_sha.get(&file.sha1)
                    .is_some_and(|matches| lookup.has_match(file, matches))
            }));
            if pending.is_empty() {
                break;
            }
        }
    }
    matches_by_sha
}

fn select_curseforge_manifest_matches(
    candidates: &[FileCandidate],
    matches_by_sha: &HashMap<String, Vec<CfResolved>>,
) -> HashMap<String, CfResolved> {
    candidates
        .iter()
        .filter_map(|item| {
            let matched = matches_by_sha
                .get(&item.sha1)?
                .iter()
                .find(|file| curseforge_link_preserves_path(&item.rel, file))?;
            Some((item.rel.clone(), matched.clone()))
        })
        .collect()
}

fn curseforge_match_for_mrpack<'a>(rel: &str, files: &'a [CfResolved]) -> Option<&'a CfResolved> {
    let expected = expected_curseforge_class_id(rel);
    let require_class = expected.is_some() && files.iter().any(|file| file.class_id.is_some());
    let mut candidates = files
        .iter()
        .filter(|file| !require_class || file.class_id == expected);
    candidates
        .clone()
        .find(|file| has_mrpack_download(&file.downloads))
        .or_else(|| candidates.next())
}

fn expected_curseforge_class_id(rel: &str) -> Option<u64> {
    curseforge_content_class_id(rel.split_once('/')?.0)
}

fn lookup_curseforge_project_classes(
    http: &reqwest::blocking::Client,
    project_ids: &HashSet<u32>,
) -> HashMap<u32, u64> {
    let mut out = HashMap::new();
    let mut ids: Vec<u32> = project_ids.iter().copied().collect();
    ids.sort_unstable();
    for chunk in ids.chunks(50) {
        let body = serde_json::json!({ "modIds": chunk, "filterPcOnly": true });
        for url in export_api_candidates(CURSEFORGE_MODS_API) {
            let Some(json) = post_export_api_json(http, &url, &body) else {
                continue;
            };
            let Some(items) = json["data"].as_array() else {
                continue;
            };
            for item in items {
                let Some(project_id) = item["id"].as_u64().and_then(|v| u32::try_from(v).ok())
                else {
                    continue;
                };
                let Some(class_id) = item["classId"].as_u64() else {
                    continue;
                };
                out.entry(project_id).or_insert(class_id);
            }
            if chunk.iter().all(|project_id| out.contains_key(project_id)) {
                break;
            }
        }
    }
    out
}

fn sha1_from_cf_hashes(value: &serde_json::Value) -> Option<String> {
    value.as_array()?.iter().find_map(|hash| {
        let algo = hash["algo"].as_u64().unwrap_or(0);
        let value = hash["value"].as_str()?.trim();
        if value.len() == 40
            && value.chars().all(|ch| ch.is_ascii_hexdigit())
            && (algo == 1 || algo == 0)
        {
            Some(value.to_ascii_lowercase())
        } else {
            None
        }
    })
}

fn curseforge_download_candidates(
    file_id: u64,
    file_name: &str,
    api_download_url: &str,
) -> Vec<String> {
    let mut urls = Vec::new();
    if file_id > 0 && !file_name.is_empty() {
        let encoded_name = urlencoding::encode(file_name);
        push_unique_url(
            &mut urls,
            format!(
                "https://edge.forgecdn.net/files/{}/{}/{}",
                file_id / 1000,
                file_id % 1000,
                encoded_name
            ),
        );
        push_unique_url(
            &mut urls,
            format!(
                "https://mediafilez.forgecdn.net/files/{}/{}/{}",
                file_id / 1000,
                file_id % 1000,
                encoded_name
            ),
        );
    }
    if !api_download_url.is_empty() {
        push_unique_url(&mut urls, api_download_url.to_string());
    }
    urls
}

fn push_unique_url(urls: &mut Vec<String>, url: String) {
    let normalized = url.trim();
    if normalized.is_empty() || urls.iter().any(|existing| existing == normalized) {
        return;
    }
    urls.push(normalized.to_string());
}

fn allowed_mrpack_downloads(urls: &[String]) -> impl Iterator<Item = &str> {
    urls.iter()
        .map(String::as_str)
        .filter(|url| is_allowed_mrpack_download(url))
        .take(MAX_MODPACK_FILE_URLS)
}

fn has_mrpack_download(urls: &[String]) -> bool {
    allowed_mrpack_downloads(urls).next().is_some()
}

fn is_allowed_mrpack_download(value: &str) -> bool {
    if value.len() > MAX_MODPACK_URL_LENGTH {
        return false;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("https") || authority.is_empty() || authority.contains('@') {
        return false;
    }
    // URL 解析器会自动补全部分非法字符，写入清单前先按 URI 字符集校验原始文本。
    if value
        .bytes()
        .any(|byte| !byte.is_ascii_alphanumeric() && !b"-._~:/?#[]@!$&'()*+,;=%".contains(&byte))
        || value.split('%').skip(1).any(|suffix| {
            !suffix
                .as_bytes()
                .get(..2)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
        })
    {
        return false;
    }

    reqwest::Url::parse(value)
        .is_ok_and(|url| crate::downloader::request::is_mrpack_manifest_url(&url))
}

#[derive(Clone, Copy)]
struct ExportArchiveLimits {
    entries: usize,
    entry_size: u64,
    total_size: u64,
    manifest_size: u64,
}

impl Default for ExportArchiveLimits {
    fn default() -> Self {
        Self {
            entries: MAX_MODPACK_ARCHIVE_ENTRIES,
            entry_size: MAX_MODPACK_ENTRY_SIZE,
            total_size: MAX_MODPACK_TOTAL_SIZE,
            manifest_size: MAX_MODPACK_MANIFEST_SIZE,
        }
    }
}

struct ExportArchiveWriter {
    inner: zip::ZipWriter<File>,
    limits: ExportArchiveLimits,
    entries: usize,
    entry_size: u64,
    entry_limit: u64,
    total_size: u64,
    entry_name: String,
}

impl ExportArchiveWriter {
    fn new(file: File) -> Self {
        let limits = ExportArchiveLimits::default();
        Self {
            inner: zip::ZipWriter::new(file),
            limits,
            entries: 0,
            entry_size: 0,
            entry_limit: limits.entry_size,
            total_size: 0,
            entry_name: String::new(),
        }
    }

    fn start_file(
        &mut self,
        name: impl AsRef<str>,
        options: zip::write::SimpleFileOptions,
    ) -> Result<(), String> {
        if self.entries >= self.limits.entries {
            return Err(format!(
                "导出文件数量超过整合包导入限制: {}",
                self.limits.entries
            ));
        }
        let name = name.as_ref();
        self.inner
            .start_file(name, options)
            .map_err(|e| e.to_string())?;
        self.entries += 1;
        self.entry_size = 0;
        self.entry_name = name.to_string();
        // 清单既占 ZIP 条目和展开总量，也遵守导入端更小的清单读取上限。
        self.entry_limit = if matches!(name, "modrinth.index.json" | "manifest.json") {
            self.limits.entry_size.min(self.limits.manifest_size)
        } else {
            self.limits.entry_size
        };
        Ok(())
    }

    fn check_write_size(&self, size: u64) -> std::io::Result<()> {
        let error = |message| std::io::Error::new(std::io::ErrorKind::InvalidData, message);
        let entry_size = self
            .entry_size
            .checked_add(size)
            .ok_or_else(|| error("导出单个文件大小溢出".to_string()))?;
        if entry_size > self.entry_limit {
            return Err(error(format!(
                "导出文件超过整合包导入大小限制: {} ({} > {} bytes)",
                self.entry_name, entry_size, self.entry_limit
            )));
        }
        let total_size = self
            .total_size
            .checked_add(size)
            .ok_or_else(|| error("导出总展开大小溢出".to_string()))?;
        if total_size > self.limits.total_size {
            return Err(error(format!(
                "导出总展开大小超过整合包导入限制: {} > {} bytes",
                total_size, self.limits.total_size
            )));
        }
        Ok(())
    }

    fn finish(self) -> Result<File, zip::result::ZipError> {
        self.inner.finish()
    }
}

impl Write for ExportArchiveWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.check_write_size(buffer.len() as u64)?;
        let written = self.inner.write(buffer)?;
        self.entry_size += written as u64;
        self.total_size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn write_zip<F>(path: &Path, write: F) -> Result<(PathBuf, usize), String>
where
    F: FnOnce(&mut ExportArchiveWriter) -> Result<usize, String>,
{
    let (temp_path, file) = create_export_temp_file(path)?;
    let result = (|| {
        let mut zip = ExportArchiveWriter::new(file);
        let written = write(&mut zip)?;
        let completed = zip.finish().map_err(|e| e.to_string())?;
        completed.sync_all().map_err(|e| e.to_string())?;
        drop(completed);
        let committed_path = commit_export_temp_file(&temp_path, path)?;
        Ok((committed_path, written))
    })();

    if let Err(error) = result {
        return Err(cleanup_export_temp_file(&temp_path, error));
    }
    result
}

fn create_export_temp_file(path: &Path) -> Result<(PathBuf, File), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "导出文件名无效".to_string())?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    for _ in 0..32 {
        let sequence = EXPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(
            ".{}.{}.{}.{}.tmp",
            file_name,
            std::process::id(),
            timestamp,
            sequence
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("创建导出临时文件失败: {}", error)),
        }
    }
    Err("创建导出临时文件失败: 临时文件名冲突".to_string())
}

fn commit_export_temp_file(temp_path: &Path, path: &Path) -> Result<PathBuf, String> {
    for index in 1..=10_000 {
        let candidate = export_candidate_path(path, index);
        if std::fs::symlink_metadata(&candidate).is_ok() {
            continue;
        }
        match move_export_without_overwrite(temp_path, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    || std::fs::symlink_metadata(&candidate).is_ok() =>
            {
            }
            Err(error) => return Err(format!("提交导出文件失败: {}", error)),
        }
    }
    Err("导出重名文件过多，请更换名称或输出目录".to_string())
}

#[cfg(windows)]
fn move_export_without_overwrite(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, target: *const u16, flags: u32) -> i32;
    }

    fn wide_path(path: &Path) -> std::io::Result<Vec<u16>> {
        let name = path.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "导出路径缺少文件名")
        })?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        // 父目录规范化会保留 Windows 扩展路径前缀，中文和超过 MAX_PATH 的目录仍可提交。
        let absolute = parent.canonicalize()?.join(name);
        let mut wide: Vec<_> = absolute.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "导出路径包含空字符",
            ));
        }
        wide.push(0);
        Ok(wide)
    }

    let source = wide_path(source)?;
    let destination = wide_path(destination)?;
    // 不设置 REPLACE_EXISTING，提交时拒绝覆盖已存在文件。
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn move_export_without_overwrite(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::hard_link(source, destination)?;
    // 硬链接已原子发布完整内容，清理临时名称失败不能误报为目标冲突并再次发布。
    let _ = std::fs::remove_file(source);
    Ok(())
}

fn cleanup_export_temp_file(temp_path: &Path, error: String) -> String {
    match std::fs::remove_file(temp_path) {
        Ok(()) => error,
        Err(cleanup_error) if cleanup_error.kind() == std::io::ErrorKind::NotFound => error,
        Err(cleanup_error) => format!("{}; 清理导出临时文件失败: {}", error, cleanup_error),
    }
}

fn write_json_file(
    zip: &mut ExportArchiveWriter,
    path: &str,
    value: &serde_json::Value,
) -> Result<(), String> {
    if let Some(files) = value["files"].as_array() {
        if files.len() > MAX_MODPACK_MANIFEST_FILES {
            return Err(format!(
                "导出清单文件数量超过整合包导入限制: {} > {}",
                files.len(),
                MAX_MODPACK_MANIFEST_FILES
            ));
        }
        if path == "modrinth.index.json" {
            let mut download_size = 0u64;
            for file in files {
                let size = file["fileSize"]
                    .as_u64()
                    .filter(|size| *size > 0 && *size <= MAX_MODPACK_ENTRY_SIZE)
                    .ok_or_else(|| "导出清单包含大小无效或超过导入限制的下载文件".to_string())?;
                download_size = download_size
                    .checked_add(size)
                    .ok_or_else(|| "导出清单下载总大小溢出".to_string())?;
                if download_size > MAX_MODPACK_TOTAL_SIZE {
                    return Err("导出清单下载总大小超过整合包导入限制".to_string());
                }
            }
        }
    }
    let data = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    write_bytes(zip, path, &data)
}

fn write_standard_overrides(
    zip: &mut ExportArchiveWriter,
    inst_dir: &Path,
    bundled_package_paths: &HashSet<String>,
    selected_paths: &HashSet<String>,
    linked_package_paths: &HashSet<String>,
) -> Result<usize, String> {
    let mut written = HashSet::new();
    let mut count = 0usize;

    for rel in bundled_package_paths {
        if should_skip_override_path(Path::new(rel)) {
            continue;
        }
        let src = safe_join(inst_dir, rel)?;
        let metadata = checked_export_metadata(inst_dir, &src)?;
        if metadata.is_file() {
            if write_file_from_disk(
                zip,
                inst_dir,
                &src,
                &format!("overrides/{}", rel),
                &mut written,
            )? {
                count += 1;
            }
        }
    }

    for rel in selected_paths {
        if should_skip_override_path(Path::new(rel)) {
            continue;
        }
        let src = safe_join(inst_dir, rel)?;
        let metadata = checked_export_metadata(inst_dir, &src)?;
        if metadata.is_dir() {
            count += write_dir_recursive(zip, inst_dir, &src, &mut written, linked_package_paths)?;
        } else if metadata.is_file() {
            if linked_package_paths.contains(rel) {
                continue;
            }
            if write_file_from_disk(
                zip,
                inst_dir,
                &src,
                &format!("overrides/{}", rel),
                &mut written,
            )? {
                count += 1;
            }
        }
    }

    Ok(count)
}

fn write_dir_recursive(
    zip: &mut ExportArchiveWriter,
    inst_dir: &Path,
    dir: &Path,
    written: &mut HashSet<String>,
    excluded_paths: &HashSet<String>,
) -> Result<usize, String> {
    let mut count = 0usize;
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let Some(metadata) = export_entry_metadata(inst_dir, &path)? else {
            continue;
        };
        let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
        if should_skip_override_file(name) {
            continue;
        }
        if metadata.is_dir() {
            count += write_dir_recursive(zip, inst_dir, &path, written, excluded_paths)?;
        } else if metadata.is_file() {
            let rel = path
                .strip_prefix(inst_dir)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            if excluded_paths.contains(&rel) {
                continue;
            }
            if write_file_from_disk(zip, inst_dir, &path, &format!("overrides/{}", rel), written)? {
                count += 1;
            }
        }
    }
    Ok(count)
}

fn write_file_from_disk(
    zip: &mut ExportArchiveWriter,
    inst_dir: &Path,
    src: &Path,
    zip_path: &str,
    written: &mut HashSet<String>,
) -> Result<bool, String> {
    let metadata = checked_export_metadata(inst_dir, src)?;
    if !metadata.is_file() {
        return Err(format!("导出路径不是普通文件: {}", src.display()));
    }
    let relative = src.strip_prefix(inst_dir).map_err(|e| e.to_string())?;
    // 写入入口再次检查整条相对路径，单独勾选文件也不能绕过目录过滤。
    if should_skip_override_path(relative) {
        return Ok(false);
    }
    let normalized = zip_path.replace('\\', "/");
    if !written.insert(normalized.clone()) {
        return Ok(false);
    }
    // 导出时固定覆盖文件。Windows 上仍有写句柄时停止导出，避免把未写完的配置装入整合包。
    let mut input = crate::downloader::fs::open_stable_read(src)?;
    if let Some(manifest) = previous_export_manifest(src) {
        if is_launcher_export(&mut input, manifest) {
            return Ok(false);
        }
        input.rewind().map_err(|error| error.to_string())?;
    }
    let expected_size = input.metadata().map_err(|e| e.to_string())?.len();
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);
    zip.start_file(&normalized, options)
        .map_err(|e| e.to_string())?;
    zip.check_write_size(expected_size)
        .map_err(|e| e.to_string())?;
    let written = std::io::copy(&mut input, zip).map_err(|e| e.to_string())?;
    if written != expected_size {
        return Err(format!("导出期间文件长度改变: {}", src.display()));
    }
    Ok(true)
}

fn checked_export_metadata(inst_dir: &Path, path: &Path) -> Result<std::fs::Metadata, String> {
    export_entry_metadata(inst_dir, path)?
        .ok_or_else(|| format!("导出路径已消失或是链接: {}", path.display()))
}

fn export_entry_metadata(
    inst_dir: &Path,
    path: &Path,
) -> Result<Option<std::fs::Metadata>, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    // 列表、包文件哈希和递归写包均忽略链接叶子，并拒绝经由链接父目录读取内容。
    if is_export_link(&metadata) {
        return Ok(None);
    }
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    let root = std::fs::canonicalize(inst_dir).map_err(|e| e.to_string())?;
    let resolved = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    if !resolved.starts_with(&root) {
        return Err(format!("拒绝导出实例目录外的路径: {}", path.display()));
    }
    Ok(Some(metadata))
}

#[cfg(test)]
mod tests {
    use super::{
        cached_curseforge_content_matches, curseforge_murmur2, export_api_candidates,
        export_curseforge_pack, export_minecraft_version, get_modpack_export_items_blocking,
        hash_package_file, resolve_export_loader, write_zip, CfResolved,
        PackageFile, EXPORT_TEMP_COUNTER, MODRINTH_VERSION_FILES_API,
    };
    use crate::instance::load_mod_runtime_snapshot;
    use crate::mod_update::{CachedModFile, UPDATE_CACHE_VERSION};
    use std::collections::HashSet;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Duration;

    fn test_root(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "oaoi-export-{}-{}-{}",
            name,
            std::process::id(),
            EXPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn remove_test_root(root: &std::path::Path) {
        let resolved = root.canonicalize().unwrap();
        assert_eq!(
            resolved.parent(),
            Some(std::env::temp_dir().canonicalize().unwrap().as_path())
        );
        assert!(resolved
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("oaoi-export-"));
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn 清单所引用的文件在导出期间无法被改写或替换() {
        let root = test_root("manifest-source");
        let mods = root.join("mods");
        let path = mods.join("已勾选.jar");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(&path, b"export file").unwrap();
        let handles = super::hold_package_files_for_export(&root, &[PackageFile {
            rel: "mods/已勾选.jar".to_string(), path: path.clone(),
        }]).unwrap();
        assert!(std::fs::write(&path, b"new file").is_err());
        assert!(std::fs::rename(&path, mods.join("另一个.jar")).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"export file");
        drop(handles);
        remove_test_root(&root);
    }

    #[test]
    fn 导出目标保留用户选择目录的全角空白() {
        let root = test_root("output-whitespace");
        let selected = root.join("导出\u{3000}");
        let neighbor = root.join("导出");
        std::fs::create_dir_all(&selected).unwrap();
        std::fs::create_dir_all(&neighbor).unwrap();
        let resolved = super::resolve_export_directory(&root, Some(&selected.to_string_lossy()));
        let (actual, _) = write_zip(&resolved.join("test.zip"), |zip| {
            super::write_bytes(zip, "config.txt", b"config")?;
            Ok(1)
        })
        .unwrap();
        assert_eq!(actual, selected.join("test.zip"));
        assert!(std::fs::read_dir(&neighbor).unwrap().next().is_none());
        assert_eq!(
            super::resolve_export_directory(&root, Some("  ")),
            root.join("exports")
        );
        remove_test_root(&root);
    }

    #[test]
    fn 导出继承解析保留父目录原名并拒绝穿越() {
        let root = test_root("inheritance-whitespace");
        for (name, version) in [("\u{3000}父版本\u{3000}", "1.20.1"), ("父版本", "1.21.1")] {
            let directory = crate::instance::version_dir(&root, name);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                crate::instance::version_json_path(&directory, name),
                serde_json::to_vec(&serde_json::json!({ "id": version })).unwrap(),
            )
            .unwrap();
        }
        let child = serde_json::json!({ "inheritsFrom": "\u{3000}父版本\u{3000}" });
        let child_dir = crate::instance::version_dir(&root, "child");
        std::fs::create_dir_all(&child_dir).unwrap();
        let child_path = crate::instance::version_json_path(&child_dir, "child");
        std::fs::write(&child_path, serde_json::to_vec(&child).unwrap()).unwrap();
        let (runtime, sources) = load_mod_runtime_snapshot(&root, "child").unwrap();
        assert_eq!(
            export_minecraft_version(&runtime.json).unwrap(),
            "1.20.1"
        );
        assert_eq!(sources.len(), 2);
        let parent = crate::instance::version_dir(&root, "\u{3000}父版本\u{3000}");
        std::fs::remove_file(crate::instance::version_json_path(
            &parent,
            "\u{3000}父版本\u{3000}",
        ))
        .unwrap();
        let (_, sources) = load_mod_runtime_snapshot(&root, "child").unwrap();
        assert_eq!(sources.len(), 1);
        std::fs::write(
            child_path,
            serde_json::to_vec(&serde_json::json!({ "inheritsFrom": "../父版本" })).unwrap(),
        ).unwrap();
        assert!(load_mod_runtime_snapshot(&root, "child").is_err());
        remove_test_root(&root);
    }

    #[test]
    fn 导出限额计入清单且失败不发布归档或残留临时文件() {
        let root = test_root("archive-limits");
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("test.zip");
        std::fs::write(&target, b"original").unwrap();
        for (entries, entry_size, total_size, manifest_size, expected) in [
            (1, 8, 8, 8, "文件数量"),
            (2, 4, 8, 8, "导出文件超过"),
            (2, 8, 6, 8, "总展开大小"),
            (2, 8, 8, 1, "manifest.json"),
        ] {
            let error = write_zip(&target, |zip| {
                zip.limits = super::ExportArchiveLimits {
                    entries,
                    entry_size,
                    total_size,
                    manifest_size,
                };
                super::write_json_file(zip, "manifest.json", &serde_json::json!({}))?;
                super::write_bytes(zip, "overrides/config.txt", b"12345")?;
                Ok(1)
            })
            .unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert_eq!(std::fs::read(&target).unwrap(), b"original");
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        }
        remove_test_root(&root);
    }

    #[test]
    fn 导出按实际写入量阻止源文件增长越过限额() {
        let root = test_root("growing-export-source");
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("test.zip");
        let error = write_zip(&target, |zip| {
            zip.limits.entry_size = 4;
            zip.start_file(
                "overrides/config.txt",
                zip::write::SimpleFileOptions::default(),
            )?;
            zip.check_write_size(3).map_err(|e| e.to_string())?;
            std::io::copy(&mut std::io::Cursor::new(b"12345"), zip).map_err(|e| e.to_string())?;
            Ok(1)
        })
        .unwrap_err();
        assert!(error.contains("导出文件超过"));
        assert!(std::fs::read_dir(&root).unwrap().next().is_none());
        remove_test_root(&root);
    }

    #[test]
    fn 导出恰好达到配额的磁盘文件可以重新通过导入校验() {
        use std::io::Read;
        let root = test_root("archive-limit-boundary");
        let instance = root.join("instance");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(instance.join("config.txt"), b"12345").unwrap();
        let target = root.join("test.zip");
        let (actual, count) = write_zip(&target, |zip| {
            zip.limits = super::ExportArchiveLimits {
                entries: 2,
                entry_size: 5,
                total_size: 7,
                manifest_size: 2,
            };
            super::write_json_file(zip, "manifest.json", &serde_json::json!({}))?;
            super::write_standard_overrides(
                zip,
                &instance,
                &std::collections::HashSet::new(),
                &std::collections::HashSet::from(["config.txt".to_string()]),
                &std::collections::HashSet::new(),
            )
        })
        .unwrap();
        assert_eq!(count, 1);
        let mut archive = zip::ZipArchive::new(std::fs::File::open(actual).unwrap()).unwrap();
        crate::modpack::validate_modpack_archive(&mut archive).unwrap();
        assert_eq!(archive.len(), 2);
        let mut contents = Vec::new();
        archive
            .by_name("overrides/config.txt")
            .unwrap()
            .read_to_end(&mut contents)
            .unwrap();
        assert_eq!(contents, b"12345");
        drop(archive);
        remove_test_root(&root);
    }

    #[test]
    fn 导出拒绝超过导入限制的清单条目和下载大小() {
        let root = test_root("manifest-limits");
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("test.mrpack");
        let file_size = crate::modpack::MAX_MODPACK_ENTRY_SIZE;
        let too_many =
            vec![serde_json::Value::Null; crate::modpack::MAX_MODPACK_MANIFEST_FILES + 1];
        for manifest in [
            serde_json::json!({ "files": too_many }),
            serde_json::json!({ "files": [{ "fileSize": 0 }] }),
            serde_json::json!({ "files": [{ "fileSize": file_size + 1 }] }),
            serde_json::json!({ "files": vec![serde_json::json!({ "fileSize": file_size }); 17] }),
        ] {
            assert!(write_zip(&target, |zip| {
                super::write_json_file(zip, "modrinth.index.json", &manifest)?;
                Ok(0)
            })
            .is_err());
            assert!(std::fs::read_dir(&root).unwrap().next().is_none());
        }
        remove_test_root(&root);
    }

    #[cfg(windows)]
    #[test]
    fn 无法读取的导出目录不影响其余预览项目() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = test_root("preview-directory-sharing");
        let instance = crate::instance::version_dir(&root.join(".minecraft"), "预览");
        let blocked = instance.join("saves");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("world.txt"), b"test").unwrap();
        std::fs::write(instance.join("options.txt"), b"settings").unwrap();
        let handle = std::fs::OpenOptions::new().access_mode(1).share_mode(0)
            .custom_flags(0x02000000).open(&blocked).unwrap();
        let preview = get_modpack_export_items_blocking(root.to_str().unwrap(), "预览",
            &super::require_instance_token_for_test(&instance)).unwrap();
        assert!(preview.items.iter().any(|item| item.path == "options.txt"));
        assert!(preview.warnings.iter().any(|warning| warning.contains("saves")));
        drop(handle);
        let output = root.join("selection.zip");
        let missing = std::collections::HashSet::from(["removed".to_string()]);
        assert!(write_zip(&output, |zip| super::write_standard_overrides(
            zip, &instance, &Default::default(), &missing, &Default::default(),
        )).is_err());
        assert!(!output.exists());
        remove_test_root(&root);
    }

    #[test]
    fn 导出列表选择与归档路径保留全角空白名称() {
        let root = test_root("whitespace-paths");
        let instance = crate::instance::version_dir(&root.join(".minecraft"), "\u{3000}实例");
        let mods = instance.join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        for name in ["a.jar", "\u{3000}a.jar"] {
            std::fs::write(mods.join(name), name.as_bytes()).unwrap();
        }
        let spaced_dir = "\u{3000}配置\u{3000}";
        std::fs::create_dir(instance.join(spaced_dir)).unwrap();
        std::fs::write(instance.join(spaced_dir).join("settings.txt"), b"settings").unwrap();
        let identity = super::require_instance_token_for_test(&instance);
        let items = get_modpack_export_items_blocking(
            &root.to_string_lossy(), "\u{3000}实例", &identity,
        ).unwrap().items;
        assert!(items.iter().any(|item| item.path == spaced_dir));
        let selected =
            super::normalize_selected_paths(vec![spaced_dir.into(), "mods/\u{3000}a.jar".into()])
                .unwrap();
        assert!(selected.contains(spaced_dir));
        let packages = super::collect_package_paths(&instance, &selected).unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].rel, "mods/\u{3000}a.jar");
        assert_eq!(
            std::fs::read(&packages[0].path).unwrap(),
            "\u{3000}a.jar".as_bytes()
        );
        remove_test_root(&root);
    }

    #[test]
    fn 导出过滤只匹配启动器断点备份格式() {
        for name in [
            "old.jar.1.oaoi-old",
            "OLD.JAR.OAOI-ONLINE-OLD",
            "mod.jar.oaoi.dl.replace.1720000000000.0.bak",
            "MOD.JAR.OAOI.DL.REPLACE.1720000000000.BAK",
        ] {
            assert!(super::should_skip_override_file(name), "{name}");
        }
        for name in [
            "user.bak",
            "mod.jar.bak",
            "mod.jar.oaoi.dl.replace.manual.bak",
            "mod.jar.oaoi.dl.replace.12..bak",
            "mod.jar.oaoi.dl.replace.12.3.extra.bak",
            "mod.jar.oaoi-old.notes",
        ] {
            assert!(!super::should_skip_override_file(name), "{name}");
        }
    }

    #[test]
    fn 两种格式导出和扫描都排除内部备份及下载旁路文件() {
        use std::collections::{HashMap, HashSet};
        use std::io::Read;
        let root = test_root("internal-sidecars");
        let game_root = root.join(".minecraft");
        let instance = game_root.join("versions/测试实例");
        let output = root.join("output");
        std::fs::create_dir_all(&output).unwrap();
        let kept = [
            "mods/current.jar",
            "config/user.bak",
            "config/nested/setting.cfg",
            "config/custom.oaoi.dl.replace.manual.bak",
        ];
        let skipped = [
            "mods/old.jar.oaoi-old",
            "mods/old.jar.1.oaoi-old",
            "mods/old.jar.oaoi-online-old",
            "mods/pending.jar.oaoi.part",
            "mods/pending.jar.oaoi.dl",
            "mods/pending.jar.oaoi.stream",
            "mods/pending.jar.oaoi.replace.bak",
            "mods/pending.jar.oaoi.dl.replace.1720000000000.0.bak",
            "mods/pending.jar.oaoi.dl.replace.1720000000000.bak",
            "mods/PENDING.JAR.OAOI.PART",
            "mods/pending.jar.oaoi.oaoi.dl.tmp",
            "mods/pending.jar.download",
            "mods/inactive.jar.disabled",
            "mods/.hidden.jar",
            "config/.cache/private.cfg",
            "config/internal.oaoi.dl/private.cfg",
        ];
        for rel in kept.iter().chain(skipped.iter()) {
            let path = instance.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, rel.as_bytes()).unwrap();
        }

        let identity = super::require_instance_token_for_test(&instance);
        let items = get_modpack_export_items_blocking(
            &game_root.to_string_lossy(), "测试实例", &identity,
        ).unwrap().items;
        assert_eq!(items.len(), 2);
        for folder in ["mods", "config"] {
            let item = items.iter().find(|item| item.path == folder).unwrap();
            let contents = kept
                .iter()
                .filter(|rel| rel.starts_with(&format!("{folder}/")))
                .collect::<Vec<_>>();
            assert_eq!(item.count, contents.len());
            assert_eq!(
                item.size,
                contents.iter().map(|rel| rel.len() as u64).sum::<u64>()
            );
        }

        let selected_files = kept
            .iter()
            .chain(skipped.iter())
            .map(|rel| rel.to_string())
            .collect::<HashSet<_>>();
        assert_eq!(
            super::normalize_selected_paths(selected_files.iter().cloned().collect()).unwrap(),
            kept.iter()
                .map(|rel| rel.to_string())
                .collect::<HashSet<_>>()
        );
        let mut results = Vec::new();
        for selected in [
            HashSet::from(["mods".to_string(), "config".to_string()]),
            selected_files.clone(),
        ] {
            let packages = super::collect_package_paths(&instance, &selected).unwrap();
            assert_eq!(packages.len(), 1);
            assert_eq!(packages[0].rel, "mods/current.jar");
            results.push(
                super::export_mrpack(
                    &output,
                    &instance,
                    "test",
                    "测试整合包",
                    "1",
                    "1.20.1",
                    "vanilla",
                    "",
                    None,
                    &[],
                    &HashMap::new(),
                    &HashMap::new(),
                    &selected,
                    &|| Ok(()),
                )
                .unwrap(),
            );
            results.push(
                export_curseforge_pack(
                    &output,
                    &instance,
                    "test",
                    "测试整合包",
                    "1",
                    "1.20.1",
                    "vanilla",
                    "",
                    None,
                    &packages,
                    &HashMap::new(),
                    &selected,
                    &|| Ok(()),
                )
                .unwrap(),
            );
        }
        for result in results {
            assert_eq!(result.total_files, kept.len());
            let mut archive =
                zip::ZipArchive::new(std::fs::File::open(&result.path).unwrap()).unwrap();
            assert_eq!(archive.len(), kept.len() + 1);
            for rel in kept {
                let mut content = String::new();
                archive
                    .by_name(&format!("overrides/{rel}"))
                    .unwrap()
                    .read_to_string(&mut content)
                    .unwrap();
                assert_eq!(content, rel);
            }
            for rel in skipped {
                assert!(
                    archive.by_name(&format!("overrides/{rel}")).is_err(),
                    "{rel}"
                );
            }
        }
        for (file_name, direct_write) in [("bundled.zip", false), ("direct.zip", true)] {
            let path = output.join(file_name);
            let (committed_path, count) = write_zip(&path, |zip| {
                if !direct_write {
                    return super::write_standard_overrides(
                        zip,
                        &instance,
                        &selected_files,
                        &HashSet::new(),
                        &HashSet::new(),
                    );
                }
                let mut written = HashSet::new();
                let mut count = 0;
                for rel in &selected_files {
                    count += usize::from(super::write_file_from_disk(
                        zip,
                        &instance,
                        &instance.join(rel),
                        &format!("overrides/{rel}"),
                        &mut written,
                    )?);
                }
                Ok(count)
            })
            .unwrap();
            assert_eq!(committed_path, path);
            assert_eq!(count, kept.len());
            let archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
            assert_eq!(archive.len(), kept.len());
        }

        let resolved = root.canonicalize().unwrap();
        assert_eq!(
            resolved.parent(),
            Some(std::env::temp_dir().canonicalize().unwrap().as_path())
        );
        assert!(resolved
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("oaoi-export-internal-sidecars-"));
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[test]
    fn 两种格式导出的旧neoforge短版本可还原正确安装器() {
        use std::collections::{HashMap, HashSet};
        let root = test_root("neoforge-roundtrip");
        let instance = root.join("instance");
        let output = root.join("output");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        for (index, version) in ["1.20.1-47.1.106", "47.1.106"].into_iter().enumerate() {
            let pack_memory = [6144, 16][index];
            let mr = super::export_mrpack(
                &output,
                &instance,
                "test",
                "测试整合包",
                "1",
                "1.20.1",
                "neoforge",
                version,
                Some(pack_memory),
                &[],
                &HashMap::new(),
                &HashMap::new(),
                &HashSet::new(),
                &|| Ok(()),
            )
            .unwrap();
            let cf = export_curseforge_pack(
                &output,
                &instance,
                "test",
                "测试整合包",
                "1",
                "1.20.1",
                "neoforge",
                version,
                Some(pack_memory),
                &[],
                &HashMap::new(),
                &HashSet::new(),
                &|| Ok(()),
            )
            .unwrap();
            let base_name = if index == 0 { "test" } else { "test-2" };
            assert_eq!(
                std::path::Path::new(&mr.path),
                output.join(format!("{base_name}.mrpack"))
            );
            assert_eq!(
                std::path::Path::new(&cf.path),
                output.join(format!("{base_name}.zip"))
            );
            for (result, manifest_name) in [(mr, "modrinth.index.json"), (cf, "manifest.json")] {
                let imported = crate::modpack::detect_modpack(
                    std::path::Path::new(&result.path), "export-memory-roundtrip",
                ).unwrap();
                assert_eq!(imported.recommended_memory_mb, Some(pack_memory));
                let mut archive =
                    zip::ZipArchive::new(std::fs::File::open(&result.path).unwrap()).unwrap();
                let manifest: serde_json::Value =
                    serde_json::from_reader(archive.by_name(manifest_name).unwrap()).unwrap();
                let (mc, loader_version) = if manifest_name == "modrinth.index.json" {
                    (
                        manifest["dependencies"]["minecraft"].as_str().unwrap(),
                        manifest["dependencies"]["neoforge"].as_str().unwrap(),
                    )
                } else {
                    (
                        manifest["minecraft"]["version"].as_str().unwrap(),
                        manifest["minecraft"]["modLoaders"][0]["id"]
                            .as_str()
                            .unwrap()
                            .strip_prefix("neoforge-")
                            .unwrap(),
                    )
                };
                assert_eq!(loader_version, "47.1.106");
                assert_eq!(
                    crate::installer::neoforge::neoforge_installer_url(mc, loader_version).unwrap(),
                    "https://maven.neoforged.net/releases/net/neoforged/forge/1.20.1-47.1.106/forge-1.20.1-47.1.106-installer.jar"
                );
            }
        }
        let resolved = root.canonicalize().unwrap();
        assert_eq!(
            resolved.parent(),
            Some(std::env::temp_dir().canonicalize().unwrap().as_path())
        );
        assert!(resolved
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("oaoi-export-neoforge-roundtrip-"));
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[test]
    fn 导出失败时清理临时文件() {
        let root = test_root("cleanup");
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("test.mrpack");

        let result = write_zip(&target, |_| Err("模拟写入失败".to_string()));

        assert!(result.is_err());
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 导出遇到已有文件和目录时自动换名() {
        let root = test_root("preserve");
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("test.zip");
        std::fs::write(&target, b"existing").unwrap();
        std::fs::create_dir(root.join("test-2.zip")).unwrap();

        let (actual_path, count) = write_zip(&target, |_| Ok(0)).unwrap();

        assert_eq!(actual_path, root.join("test-3.zip"));
        assert_eq!(count, 0);
        assert!(
            zip::ZipArchive::new(std::fs::File::open(actual_path).unwrap())
                .unwrap()
                .is_empty()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"existing");
        assert!(root.join("test-2.zip").is_dir());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 3);
        remove_test_root(&root);
    }

    #[test]
    fn 原子提交在多个线程抢占同一目标时只允许一个成功() {
        let root = test_root("atomic-race");
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("整合包.zip");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for index in 0..8 {
            let source = root.join(format!("{index}.tmp"));
            let payload = format!("完整导出内容-{index}");
            std::fs::write(&source, &payload).unwrap();
            let target = target.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                let result = super::move_export_without_overwrite(&source, &target);
                (source, payload, result)
            }));
        }
        let mut successful = 0;
        for thread in threads {
            let (source, payload, result) = thread.join().unwrap();
            match result {
                Ok(()) => {
                    successful += 1;
                    assert!(!source.exists());
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), payload);
                }
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
                    assert_eq!(std::fs::read_to_string(source).unwrap(), payload);
                }
            }
        }
        assert_eq!(successful, 1);
        remove_test_root(&root);
    }

    #[test]
    fn 并行同名导出返回独立完整压缩包且不残留临时文件() {
        use std::collections::HashSet;
        use std::io::Read;
        let root = test_root("parallel-zips");
        for extension in ["zip", "mrpack"] {
            let output = root.join(extension);
            std::fs::create_dir_all(&output).unwrap();
            let target = output.join(format!("同名整合包.{extension}"));
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let mut threads = Vec::new();
            for index in 0..8 {
                let target = target.clone();
                let barrier = barrier.clone();
                threads.push(std::thread::spawn(move || {
                    let payload = format!("实例-{index}的配置内容");
                    let result = write_zip(&target, |zip| {
                        super::write_bytes(zip, "overrides/config.txt", payload.as_bytes())?;
                        // 所有任务均完成各自内容写入后才允许提交，模拟不同实例同时导出。
                        barrier.wait();
                        Ok(1)
                    });
                    (payload, result)
                }));
            }
            let mut paths = HashSet::new();
            for thread in threads {
                let (payload, result) = thread.join().unwrap();
                let (path, count) = result.unwrap();
                assert!(paths.insert(path.clone()));
                assert_eq!(count, 1);
                let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
                assert_eq!(archive.len(), 1);
                let mut actual = String::new();
                archive
                    .by_name("overrides/config.txt")
                    .unwrap()
                    .read_to_string(&mut actual)
                    .unwrap();
                assert_eq!(actual, payload);
            }
            for index in 1..=8 {
                assert!(paths.contains(&super::export_candidate_path(&target, index)));
            }
            assert_eq!(std::fs::read_dir(output).unwrap().count(), 8);
        }
        remove_test_root(&root);
    }

    #[cfg(windows)]
    #[test]
    fn 中文长路径导出保留已有文件并返回换名后的路径() {
        use std::os::windows::ffi::OsStrExt;
        let root = test_root("long-path");
        std::fs::create_dir_all(&root).unwrap();
        let mut output = root.clone();
        while output.as_os_str().encode_wide().count() < 280 {
            output.push("中文整合包导出长目录");
        }
        std::fs::create_dir_all(&output).unwrap();
        let target = output.join("测试整合包.mrpack");
        std::fs::write(&target, b"existing").unwrap();

        let (actual_path, count) = write_zip(&target, |zip| {
            super::write_bytes(zip, "config.txt", "中文配置".as_bytes())?;
            Ok(1)
        })
        .unwrap();

        assert_eq!(actual_path, output.join("测试整合包-2.mrpack"));
        assert_eq!(count, 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"existing");
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&actual_path).unwrap()).unwrap();
        let mut content = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("config.txt").unwrap(), &mut content)
            .unwrap();
        assert_eq!(content, "中文配置");
        drop(archive);
        assert_eq!(std::fs::read_dir(output).unwrap().count(), 2);
        remove_test_root(&root);
    }

    #[test]
    fn 导出项目扫描等待_mod_事务锁() {
        let root = test_root("mod-lock");
        let game_dir = root.join(".minecraft");
        let instance_dir = game_dir.join("versions").join("测试实例");
        std::fs::create_dir_all(instance_dir.join("mods")).unwrap();
        std::fs::write(instance_dir.join("mods").join("test.jar"), b"mod").unwrap();
        let game_dir_text = game_dir.to_string_lossy().to_string();
        let lock = crate::mod_manager::mod_mutation_lock(&game_dir_text, "测试实例").unwrap();
        let guard = lock.lock().unwrap();
        let identity = super::require_instance_token_for_test(&instance_dir);
        let (sender, receiver) = mpsc::channel();

        std::thread::spawn(move || {
            let result = get_modpack_export_items_blocking(&game_dir_text, "测试实例", &identity);
            sender.send(result).unwrap();
        });

        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
        drop(guard);
        assert!(receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn interrupted_export_fixture(
        name: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = test_root(name);
        let game_root = root.join(".minecraft");
        let instance_name = "中断更新实例";
        let mods_dir = game_root.join("versions").join(instance_name).join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        let old_path = mods_dir.join("old.jar");
        let new_path = mods_dir.join("new.jar");
        std::fs::write(&old_path, b"old").unwrap();
        std::fs::write(&new_path, b"new version").unwrap();
        std::fs::write(mods_dir.join("peer.jar"), b"peer").unwrap();
        let transaction =
            crate::mod_update::begin_online_mod_transaction(&game_root, instance_name).unwrap();
        let backup = crate::mod_update::prepare_online_mod_replacement(
            &game_root,
            instance_name,
            &transaction,
            &old_path,
            &new_path,
            &crate::downloader::fs::hash_file_sha1(&new_path).unwrap(),
            false,
        )
        .unwrap();
        std::fs::rename(&old_path, &backup).unwrap();
        (root, game_root, backup)
    }

    #[test]
    fn 导出扫描先恢复中断更新再统计文件() {
        let (root, game_root, backup) = interrupted_export_fixture("recover-before-scan");
        let identity = super::require_instance_token_for_test(&game_root.join("versions/中断更新实例"));
        let items = get_modpack_export_items_blocking(
            &game_root.to_string_lossy(), "中断更新实例", &identity,
        ).unwrap().items;
        let mods = items.iter().find(|item| item.path == "mods").unwrap();

        assert_eq!(mods.count, 2);
        assert_eq!(mods.size, 7);
        assert!(!backup.exists());
        let mods_dir = game_root.join("versions/中断更新实例/mods");
        assert_eq!(std::fs::read(mods_dir.join("old.jar")).unwrap(), b"old");
        assert!(!mods_dir.join("new.jar").exists());
        assert!(
            !crate::mod_update::recover_uncommitted_mod_update_transaction(
                &game_root,
                "中断更新实例",
                &mods_dir,
            )
            .unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 导出扫描在中断更新恢复失败时只隐藏受影响的目录() {
        let (root, game_root, backup) = interrupted_export_fixture("reject-mixed-scan");
        std::fs::remove_file(&backup).unwrap();
        let instance = game_root.join("versions/中断更新实例");
        for directory in ["config", "resourcepacks"] {
            let path = instance.join(directory);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("item.txt"), b"content").unwrap();
        }

        let identity = super::require_instance_token_for_test(&instance);
        let preview = get_modpack_export_items_blocking(
            &game_root.to_string_lossy(), "中断更新实例", &identity,
        ).unwrap();

        assert!(preview.warnings.iter().any(|warning| warning.contains("自动恢复失败")));
        assert_eq!(
            preview.items.iter().map(|item| item.path.as_str()).collect::<HashSet<_>>(),
            HashSet::from(["config", "resourcepacks"])
        );
        for selected_path in ["config", "resourcepacks", "mods"] {
            let result = super::recover_selected_export_content(
                &game_root, "中断更新实例", &instance, &HashSet::from([selected_path.to_string()]),
            );
            assert_eq!(result.is_err(), selected_path == "mods");
        }
        let mods_dir = game_root.join("versions/中断更新实例/mods");
        assert_eq!(
            std::fs::read(mods_dir.join("new.jar")).unwrap(),
            b"new version"
        );
        assert_eq!(std::fs::read(mods_dir.join("peer.jar")).unwrap(), b"peer");
        assert!(
            crate::mod_update::begin_online_mod_transaction(&game_root, "中断更新实例").is_err()
        );
        assert!(!game_root.join("exports").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn export_minecraft_version_follows_inheritance_chain() {
        let root = test_root("inheritance");
        let game_root = root.join(".minecraft");
        let parent_dir = game_root.join("versions").join("1.20.1");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::write(
            parent_dir.join("1.20.1.json"),
            serde_json::to_vec(&serde_json::json!({ "id": "1.20.1" })).unwrap(),
        )
        .unwrap();
        let child = serde_json::json!({
            "id": "custom-forge",
            "inheritsFrom": "1.20.1"
        });
        let child_dir = game_root.join("versions").join("custom-forge");
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(child_dir.join("custom-forge.json"), serde_json::to_vec(&child).unwrap()).unwrap();
        let (runtime, _) = load_mod_runtime_snapshot(&game_root, "custom-forge").unwrap();
        let version = export_minecraft_version(&runtime.json).unwrap();

        assert_eq!(version, "1.20.1");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn export_loader_follows_inheritance_chain() {
        let root = test_root("loader-inheritance");
        let game_root = root.join(".minecraft");
        let parent_dir = game_root.join("versions").join("fabric-parent");
        let child_dir = game_root.join("versions").join("custom-child");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(
            parent_dir.join("fabric-parent.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "fabric-parent",
                "libraries": [
                    { "name": "net.fabricmc:fabric-loader:0.16.10" },
                    { "name": "net.fabricmc:intermediary:1.21.1" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            child_dir.join("custom-child.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "custom-child",
                "inheritsFrom": "fabric-parent"
            }))
            .unwrap(),
        )
        .unwrap();

        for name in ["fabric-parent", "custom-child"] {
            let (runtime, _) = load_mod_runtime_snapshot(&game_root, name).unwrap();
            let loader = resolve_export_loader(&runtime.json, name).unwrap();
            assert_eq!(loader, ("fabric".to_string(), "0.16.10".to_string()));
            assert_eq!(export_minecraft_version(&runtime.json).unwrap(), "1.21.1");
        }

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 导出拒绝显式声明但没有版本的加载器() {
        let root = test_root("loader-declared-without-version");
        let child = serde_json::json!({
            "id": "profile",
            "inheritsFrom": "missing-parent",
            "loader": {"type":"fabric"}
        });
        let child_dir = crate::instance::version_dir(&root, "profile");
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(
            child_dir.join("profile.json"),
            serde_json::to_vec(&child).unwrap(),
        )
        .unwrap();
        let (runtime, _) = load_mod_runtime_snapshot(&root, "profile").unwrap();
        assert!(
            matches!(resolve_export_loader(&runtime.json, "profile"), Err(error) if error.contains("fabric 缺少 Loader 版本"))
        );
        remove_test_root(&root);
    }

    #[test]
    fn export_loader_falls_back_to_current_json_when_parent_is_missing() {
        let root = test_root("loader-missing-parent");
        let game_root = root.join(".minecraft");
        let child_dir = game_root.join("versions").join("custom-forge");
        let child = serde_json::json!({
            "id": "custom-forge",
            "inheritsFrom": "missing-parent",
            "libraries": [{ "name": "net.minecraftforge:forge:1.20.1-47.3.0" }]
        });
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(
            child_dir.join("custom-forge.json"),
            serde_json::to_vec(&child).unwrap(),
        )
        .unwrap();

        let (runtime, sources) = load_mod_runtime_snapshot(&game_root, "custom-forge").unwrap();
        let loader = resolve_export_loader(&runtime.json, "custom-forge").unwrap();

        assert_eq!(sources.len(), 1);
        assert_eq!(loader, ("forge".to_string(), "1.20.1-47.3.0".to_string()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 独立实例从所引用客户端配置解析导出游戏版本() {
        let root = test_root("explicit-client-version-export");
        for (name, json) in [
            ("client-alias", r#"{"id":"1.20.1","mainClass":"net.minecraft.client.main.Main"}"#),
            ("profile", r#"{"id":"private-profile","jar":"client-alias","mainClass":"custom.Main"}"#),
        ] {
            let dir = crate::instance::version_dir(&root, name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{name}.json")), json).unwrap();
        }
        let (runtime, sources) = load_mod_runtime_snapshot(&root, "profile").unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(runtime.jar_version, "client-alias");
        assert_eq!(runtime.json["mainClass"], "custom.Main");
        assert_eq!(super::export_minecraft_version(&runtime.json).unwrap(), "1.20.1");
        remove_test_root(&root);
    }

    #[cfg(windows)]
    #[test]
    fn 被占用的配置压缩包保留整个目录的导出预览() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = test_root("preview-locked-archive");
        let config = root.join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("settings.toml"), b"setting = true").unwrap();
        let path = config.join("saved-settings.zip");
        std::fs::write(&path, b"settings").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let mut warnings = Vec::new();
        let item = super::preview_export_root(&root, &config, "config", &mut warnings)
            .unwrap().unwrap();
        assert_eq!(item.path, "config");
        assert!(item.count >= 1);
        assert!(warnings.iter().any(|warning| warning.contains("saved-settings.zip")));
        drop(held);
        remove_test_root(&root);
    }

    #[test]
    fn 重复导出跳过旧整合包而保留普通配置_zip() {
        let root = test_root("ignore-previous-modpack-exports");
        let instance = root.join("instance");
        let config = instance.join("config");
        std::fs::create_dir_all(&config).unwrap();
        write_zip(&config.join("settings.zip"), |zip| {
            super::write_bytes(zip, "manifest.json", br#"{"kind":"settings"}"#)?;
            Ok(1)
        }).unwrap();
        let selected = HashSet::from(["config".to_string()]);
        let verify = || Ok(());
        let export_mrpack = || super::export_mrpack(
            &config, &instance, "modpack", "modpack", "1", "1.21.1",
            "vanilla", "", None, &[], &Default::default(), &Default::default(), &selected, &verify,
        );
        let first = export_mrpack().unwrap();
        assert!(first.path.ends_with("modpack.mrpack"));
        let second = export_curseforge_pack(
            &config, &instance, "modpack", "modpack", "1", "1.21.1",
            "vanilla", "", None, &[], &Default::default(), &selected, &verify,
        ).unwrap();
        let third = export_mrpack().unwrap();
        for result in [second, third] {
            let mut archive = zip::ZipArchive::new(std::fs::File::open(result.path).unwrap()).unwrap();
            assert_eq!(archive.len(), 2);
            assert!(archive.by_name("overrides/config/settings.zip").is_ok());
        }
        assert_eq!(super::dir_stats(&instance, &config, &mut Vec::new()).unwrap().1, 1);
        remove_test_root(&root);
    }

    #[test]
    fn curseforge_fingerprint_streaming_matches_in_memory_algorithm() {
        let root = test_root("streaming-fingerprint");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("large.jar");
        let mut content = Vec::new();
        for index in 0..200_000u32 {
            content.extend_from_slice(format!("entry-{index}\r\n ").as_bytes());
        }
        std::fs::write(&path, &content).unwrap();
        let normalized = content
            .iter()
            .copied()
            .filter(|byte| !matches!(*byte, 9 | 10 | 13 | 32))
            .collect::<Vec<_>>();

        let (_, _, fingerprint, size) = hash_package_file(&path).unwrap();

        assert_eq!(fingerprint, curseforge_murmur2(&normalized));
        assert_eq!(size, content.len() as u64);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn export_api_candidates_are_mirror_first() {
        let candidates = export_api_candidates(MODRINTH_VERSION_FILES_API);

        assert_eq!(
            candidates,
            vec![
                "https://mod.mcimirror.top/modrinth/v2/version_files".to_string(),
                MODRINTH_VERSION_FILES_API.to_string(),
            ]
        );
    }

    #[test]
    fn curseforge_cache_rejects_same_size_changed_content() {
        let root = test_root("cf-cache-hash");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("mod.jar");
        std::fs::write(&path, b"aaaa").unwrap();
        let mut cached = CachedModFile::default();
        cached.size = 4;
        cached.sha1 = Some(sha1_smol::Sha1::from(b"bbbb").digest().to_string());
        assert!(!cached_curseforge_content_matches(&path, &cached, 4).unwrap());

        cached.sha1 = Some(sha1_smol::Sha1::from(b"aaaa").digest().to_string());
        assert!(cached_curseforge_content_matches(&path, &cached, 4).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 本地重命名_cf文件导出仅写入允许的_mrpack_链接() {
        let root = test_root("cf-renamed-mrpack");
        let instance = crate::instance::version_dir(&root, "instance");
        let output = root.join("output");
        let cache_dir = root
            .join(super::MOD_UPDATE_CACHE_DIR)
            .join(super::MOD_UPDATE_CACHE_SUBDIR);
        std::fs::create_dir_all(instance.join("Mods")).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        let path = instance.join("Mods/本地改名.jar");
        std::fs::write(&path, b"original").unwrap();
        let (sha1, sha512, cf_fingerprint, size) = hash_package_file(&path).unwrap();
        let candidates = vec![super::FileCandidate {
            rel: "Mods/本地改名.jar".into(),
            size,
            sha1: sha1.clone(),
            sha512,
            cf_fingerprint,
        }];
        let real_url = "https://edge.forgecdn.net/files/123/456/original.jar";
        let allowed_url =
            "https://github.com/example/example/releases/download/1/original%20mod.jar";
        for (known, downloads) in [
            (false, vec![]),
            (true, vec![]),
            (true, vec![real_url]),
            (true, vec![real_url, allowed_url]),
        ] {
            let mut cache = serde_json::json!({
                "version": UPDATE_CACHE_VERSION,
                "name": "instance",
                "mcVersion": "1.21",
                "loader": "fabric",
                "checkedAt": 0,
                "files": {},
            });
            if known {
                cache["files"]["renamed"] = serde_json::json!({
                    "fileName": "本地改名.jar.disabled",
                    "rel": "mods/本地改名.jar.disabled",
                    "size": size,
                    "modifiedMs": 0,
                    "sha1": sha1,
                    "curseforgeProjectId": 7,
                    "curseforgeFileId": 123456,
                    "mrpackDownloads": downloads,
                    "mrpackSource": "curseforge",
                });

                // 旧版只有猜测来源时，前缀和本地摘要相同也不能用于导出。
                cache["version"] = 13.into();
                let serialized = serde_json::to_vec(&cache).unwrap();
                let cache_path = cache_dir.join("instance.json");
                std::fs::write(&cache_path, &serialized).unwrap();
                assert!(super::load_cached_curseforge_matches(&root, "instance", &candidates)
                    .is_empty());
                assert_eq!(std::fs::read(&cache_path).unwrap(), serialized);
                cache["version"] = UPDATE_CACHE_VERSION.into();
            }
            std::fs::write(
                cache_dir.join("instance.json"),
                serde_json::to_vec(&cache).unwrap(),
            )
            .unwrap();
            let matches = super::load_cached_curseforge_matches(&root, "instance", &candidates);
            if known {
                assert_eq!(matches[&sha1].downloads, downloads);
            } else {
                assert!(matches.is_empty());
            }
            let before_count = std::fs::read_dir(&output).unwrap().count();
            let result = super::export_mrpack(
                &output,
                &instance,
                "pack",
                "pack",
                "1",
                "1.21",
                "fabric",
                "0.16",
                None,
                &candidates,
                &std::collections::HashMap::new(),
                &matches,
                &std::collections::HashSet::from(["Mods".to_string()]),
                &|| Ok(()),
            );
            if known && !downloads.contains(&allowed_url) {
                assert!(result.err().unwrap().contains("Mods/本地改名.jar"));
                assert_eq!(std::fs::read_dir(&output).unwrap().count(), before_count);
                continue;
            }
            let result = result.unwrap();
            let mut archive =
                zip::ZipArchive::new(std::fs::File::open(&result.path).unwrap()).unwrap();
            if downloads.is_empty() {
                assert_eq!(result.bundled_files, 1);
                assert!(archive.by_name("overrides/Mods/本地改名.jar").is_ok());
            } else {
                assert_eq!(result.linked_files, 1);
                let index: serde_json::Value =
                    serde_json::from_reader(archive.by_name("modrinth.index.json").unwrap())
                        .unwrap();
                assert_eq!(
                    index["files"][0]["downloads"],
                    serde_json::json!([allowed_url])
                );
                assert!(archive.by_name("overrides/Mods/本地改名.jar").is_err());
            }
        }
        remove_test_root(&root);
    }

    #[test]
    fn 离线导出核对三类curseforge文件的最终摘要和来源() {
        let root = test_root("verified-cf-offline-export");
        let name = "来源实例";
        let instance = crate::instance::version_dir(&root, name);
        let output = root.join("output");
        std::fs::create_dir_all(&output).unwrap();
        let mut sources = Vec::new();
        let mut packages = Vec::new();
        let paths = ["mods", "resourcepacks", "shaderpacks"];
        for (index, directory) in paths.into_iter().enumerate() {
            let file_name = format!("file-{index}.zip");
            let file_id = u32::try_from(index + 1).unwrap();
            let rel = format!("{directory}/{file_name}");
            let path = instance.join(&rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, [file_id as u8]).unwrap();
            let sha1 = super::hash_sha1_file(&path).unwrap();
            let source = super::CurseForgeFileSource::from_platform_file(
                &serde_json::json!({
                    "modId": 8, "id": file_id, "fileName": file_name,
                    "hashes": [{ "algo": 1, "value": sha1 }],
                    "downloadUrl": "https://edge.forgecdn.net/official/files/file.zip",
                }),
                8,
                file_id,
                super::curseforge_content_class_id(directory),
            )
            .unwrap();
            sources.push((rel.clone(), source));
            packages.push(super::PackageFile { rel, path });
        }
        crate::mod_update::save_verified_curseforge_sources(&root, name, sources).unwrap();
        let manifest =
            super::load_cached_curseforge_matches_for_packages(&root, name, &packages, &mut Vec::new()).unwrap();
        assert!(packages.iter().all(|file| {
            super::curseforge_link_preserves_path(&file.rel, &manifest[&file.rel])
        }));

        let renamed = packages[0].path.with_file_name("renamed.zip.disabled");
        std::fs::rename(&packages[0].path, &renamed).unwrap();
        packages[0].path = renamed;
        packages[0].rel = "mods/renamed.zip.disabled".to_string();
        let candidates = packages
            .iter()
            .map(|package| {
                let (sha1, sha512, cf_fingerprint, size) =
                    super::hash_package_file(&package.path).unwrap();
                super::FileCandidate {
                    rel: package.rel.clone(),
                    size,
                    sha1,
                    sha512,
                    cf_fingerprint,
                }
            })
            .collect::<Vec<_>>();
        let mut matches = std::collections::HashMap::new();
        super::extend_verified_curseforge_matches_for_mrpack(
            &root,
            name,
            &candidates,
            &mut matches,
            &mut Vec::new(),
        );
        assert_eq!(matches.len(), 3);
        let error = super::export_mrpack(
            &output,
            &instance,
            "pack",
            "pack",
            "1",
            "1.21",
            "fabric",
            "0.16",
            None,
            &candidates,
            &std::collections::HashMap::new(),
            &matches,
            &paths.into_iter().map(str::to_string).collect(),
            &|| Ok(()),
        )
        .err()
        .unwrap();
        assert!(packages.iter().all(|file| error.contains(&file.rel)));
        assert_eq!(std::fs::read_dir(&output).unwrap().count(), 0);

        std::fs::write(&packages[1].path, [99]).unwrap();
        let manifest =
            super::load_cached_curseforge_matches_for_packages(&root, name, &packages, &mut Vec::new()).unwrap();
        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest[&packages[2].rel].file_id, 3);
        std::fs::rename(&instance, root.join("old-instance")).unwrap();
        std::fs::create_dir(&instance).unwrap();
        assert!(
            crate::mod_update::load_verified_curseforge_sources(&root, name)
                .unwrap()
                .is_empty()
        );
        remove_test_root(&root);
    }

    #[test]
    fn mrpack_下载地址要求合法_https_和允许的域名() {
        for host in [
            "cdn.modrinth.com",
            "github.com",
            "raw.githubusercontent.com",
            "gitlab.com",
        ] {
            assert!(super::is_allowed_mrpack_download(&format!(
                "https://{host}/repo/mod%20file.jar"
            )));
        }
        for url in [
            "http://github.com/mod.jar",
            "https://github.com.example.invalid/mod.jar",
            "https://github.com/mod file.jar",
            "https://github.com/mod%.jar",
            "https://github.com/模组.jar",
        ] {
            assert!(!super::is_allowed_mrpack_download(url), "{url}");
        }
    }

    #[test]
    fn mrpack_导出遵守导入对下载地址数量和长度的限制() {
        let limit = super::MAX_MODPACK_FILE_URLS;
        let prefix = "https://cdn.modrinth.com/data/";
        let too_long = format!(
            "{prefix}{}",
            "x".repeat(super::MAX_MODPACK_URL_LENGTH + 1 - prefix.len()),
        );
        let mut urls = vec![too_long];
        urls.extend((0..=limit).map(|i| format!("{prefix}{i}.jar")));

        let accepted = super::allowed_mrpack_downloads(&urls).collect::<Vec<_>>();
        assert_eq!(accepted, urls[1..=limit].iter().map(String::as_str).collect::<Vec<_>>());
    }

    #[test]
    fn curseforge_指纹回退补齐同身份文件名和可用下载源() {
        let sha1 = "a".repeat(40);
        let candidates = [super::FileCandidate {
            rel: "mods/known.jar".to_string(),
            sha1: sha1.clone(),
            sha512: String::new(),
            cf_fingerprint: 27,
            size: 128,
        }];
        for lookup in [super::CurseForgeExportLookup::Manifest, super::CurseForgeExportLookup::Downloads] {
            let mut requests = Vec::new();
            let matches = super::lookup_curseforge_fingerprints_with(
                &candidates, lookup,
                |url, body| {
                    requests.push(url.to_string());
                    assert_eq!(body["fingerprints"], serde_json::json!([27]));
                    let mut file = serde_json::json!({
                        "id": 123456, "modId": 7,
                        "hashes": [{"algo": 1, "value": sha1}],
                    });
                    if url == super::CURSEFORGE_FINGERPRINTS_API {
                        file["fileName"] = serde_json::json!("known.jar");
                        file["downloadUrl"] = serde_json::json!("https://github.com/local/test/releases/download/v1/known.jar");
                    }
                    Some(serde_json::json!({"data": {"exactMatches": [{"id": 7, "file": file}]}}))
                },
                |projects| {
                    assert_eq!(projects, &std::collections::HashSet::from([7]));
                    std::collections::HashMap::from([(7, 6)])
                },
            );
            assert_eq!(requests, super::export_api_candidates(super::CURSEFORGE_FINGERPRINTS_API));
            let files = &matches[&sha1];
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_name.as_deref(), Some("known.jar"));
            assert!(super::has_mrpack_download(&files[0].downloads));
            assert!(lookup.has_match(&candidates[0], files));
        }
    }

    #[test]
    fn curseforge_相同摘要按相对路径独立选择制品() {
        use std::collections::HashMap;

        let candidates = [
            "mods/same.jar",
            "resourcepacks/same.jar",
            "shaderpacks/same.jar",
        ]
        .map(|rel| super::FileCandidate {
            rel: rel.to_string(),
            sha1: "same-sha1".to_string(),
            sha512: String::new(),
            cf_fingerprint: 11,
            size: 128,
        });
        let matches = [(7, Some(6)), (8, Some(12)), (9, None)].map(|(id, class_id)| CfResolved {
            project_id: id,
            file_id: id,
            file_name: Some("same.jar".to_string()),
            class_id,
            downloads: Vec::new(),
        });
        let matched = super::select_curseforge_manifest_matches(
            &candidates,
            &HashMap::from([("same-sha1".to_string(), matches.to_vec())]),
        );
        assert_eq!(matched.len(), 2);
        assert_eq!(matched["mods/same.jar"].file_id, 7);
        assert_eq!(matched["resourcepacks/same.jar"].file_id, 8);
        assert!(!matched.contains_key("shaderpacks/same.jar"));
    }

    #[test]
    fn curseforge_export_preserves_local_package_names_with_settings() {
        use std::collections::{HashMap, HashSet};
        use std::io::Read;

        let root = test_root("cf-original-names");
        let instance = root.join("instance");
        let output = root.join("export");
        std::fs::create_dir_all(&output).unwrap();
        let package_data = [
            (
                "resourcepacks/自定义材质.zip",
                Some("original-resource.zip"),
                1,
            ),
            ("shaderpacks/自定义光影.zip", Some("original-shader.zip"), 2),
            ("resourcepacks/unknown.zip", None, 3),
            ("resourcepacks/official.zip", Some("official.zip"), 4),
            ("mods/original.jar", Some("original.jar"), 5),
            ("mods/本地重命名.jar", Some("published.jar"), 6),
            ("mods/cached.jar", None, 7),
            ("shaderpacks/other-class.zip", Some("other-class.zip"), 8),
        ];
        let mut packages = Vec::new();
        let mut matches = HashMap::new();
        for (rel, platform_name, id) in package_data {
            let path = instance.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, rel.as_bytes()).unwrap();
            packages.push(PackageFile {
                rel: rel.to_string(),
                path,
            });
            matches.insert(
                rel.to_string(),
                CfResolved {
                    project_id: id,
                    file_id: id,
                    file_name: platform_name.map(str::to_string),
                    class_id: if id == 8 {
                        Some(12)
                    } else {
                        super::expected_curseforge_class_id(rel)
                    },
                    downloads: Vec::new(),
                },
            );
        }
        let settings = [
            (
                "options.txt",
                "resourcePacks:[\"vanilla\",\"file/自定义材质.zip\"]\n",
            ),
            ("optionsshaders.txt", "shaderPack=自定义光影.zip\n"),
        ];
        for (name, content) in settings {
            std::fs::write(instance.join(name), content.as_bytes()).unwrap();
        }
        let selected = [
            "mods",
            "resourcepacks",
            "shaderpacks",
            "options.txt",
            "optionsshaders.txt",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<HashSet<_>>();
        let result = export_curseforge_pack(
            &output, &instance, "test", "Test", "1.0", "1.20.1", "vanilla", "", None, &packages,
            &matches, &selected, &|| Ok(()),
        )
        .unwrap();
        assert_eq!(result.linked_files, 2);
        assert_eq!(result.bundled_files, 8);
        let file = std::fs::File::open(&result.path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_reader(archive.by_name("manifest.json").unwrap()).unwrap();
        let ids = manifest["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["fileID"].as_u64().unwrap())
            .collect::<HashSet<_>>();
        assert_eq!(ids, HashSet::from([4, 5]));
        for rel in [
            "resourcepacks/自定义材质.zip",
            "shaderpacks/自定义光影.zip",
            "resourcepacks/unknown.zip",
            "mods/本地重命名.jar",
            "mods/cached.jar",
            "shaderpacks/other-class.zip",
        ] {
            let mut content = Vec::new();
            archive
                .by_name(&format!("overrides/{rel}"))
                .unwrap()
                .read_to_end(&mut content)
                .unwrap();
            assert_eq!(content, rel.as_bytes());
        }
        for (name, expected) in settings {
            let mut content = String::new();
            archive
                .by_name(&format!("overrides/{name}"))
                .unwrap()
                .read_to_string(&mut content)
                .unwrap();
            assert_eq!(content, expected);
        }
        assert!(archive
            .by_name("overrides/resourcepacks/official.zip")
            .is_err());
        assert!(archive.by_name("overrides/mods/original.jar").is_err());
        drop(archive);
        let canonical = root.canonicalize().unwrap();
        assert_eq!(
            canonical.parent(),
            Some(std::env::temp_dir().canonicalize().unwrap().as_path())
        );
        assert!(canonical
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("oaoi-export-cf-original-names-"));
        std::fs::remove_dir_all(canonical).unwrap();
    }
}

fn is_export_link(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    is_windows_reparse_point(metadata)
}

#[cfg(windows)]
fn is_windows_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn write_bytes(zip: &mut ExportArchiveWriter, path: &str, data: &[u8]) -> Result<(), String> {
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);
    zip.start_file(path.replace('\\', "/"), options)
        .map_err(|e| e.to_string())?;
    zip.write_all(data).map_err(|e| e.to_string())
}

fn should_skip_override_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    // 启动器的回滚备份和下载断点只用于本机恢复，不属于整合包内容。
    lower.starts_with('.')
        || lower.ends_with(".tmp")
        || lower.ends_with(".download")
        || lower.ends_with(".disabled")
        || lower.ends_with(".oaoi-old")
        || lower.ends_with(".oaoi-online-old")
        || lower.ends_with(".oaoi.part")
        || lower.ends_with(".oaoi.dl")
        || lower.ends_with(".oaoi.stream")
        || lower.ends_with(".oaoi.replace.bak")
        || is_resume_backup_file(&lower)
}

fn previous_export_manifest(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?;
    if extension.eq_ignore_ascii_case("mrpack") {
        Some("modrinth.index.json")
    } else if extension.eq_ignore_ascii_case("zip") {
        Some("manifest.json")
    } else {
        None
    }
}

fn is_exported_modpack_file(path: &Path) -> Result<bool, String> {
    let Some(manifest) = previous_export_manifest(path) else { return Ok(false) };
    let mut file = crate::downloader::fs::open_stable_read(path)?;
    Ok(is_launcher_export(&mut file, manifest))
}

fn is_launcher_export(file: &mut File, manifest: &str) -> bool {
    let Ok(mut archive) = zip::ZipArchive::new(file) else { return false };
    let Ok(entry) = archive.by_name(manifest) else { return false };
    let mut bytes = Vec::new();
    if entry.size() > MAX_MODPACK_MANIFEST_SIZE
        || entry.take(MAX_MODPACK_MANIFEST_SIZE + 1).read_to_end(&mut bytes).is_err()
        || bytes.len() as u64 > MAX_MODPACK_MANIFEST_SIZE
    {
        return false;
    }
    let Ok(data) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return false };
    if manifest == "modrinth.index.json" {
        data["summary"] == "Exported by oaoi"
            && data["game"] == "minecraft"
            && data["formatVersion"].as_u64() == Some(1)
            && data["dependencies"]["minecraft"].is_string()
    } else {
        data["author"] == "oaoi"
            && data["manifestType"] == "minecraftModpack"
            && data["manifestVersion"].as_u64() == Some(1)
            && data["minecraft"]["version"].is_string()
    }
}

fn is_resume_backup_file(lower_name: &str) -> bool {
    let Some((_, suffix)) = lower_name
        .strip_suffix(".bak")
        .and_then(|name| name.rsplit_once(".oaoi.dl.replace."))
    else {
        return false;
    };
    // 断点备份使用时间戳和可选序号；精确匹配，保留普通用户的 .bak 文件。
    let parts = suffix.split('.').collect::<Vec<_>>();
    (parts.len() == 1 || parts.len() == 2)
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn should_skip_override_path(relative_path: &Path) -> bool {
    relative_path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(should_skip_override_file)
    })
}

fn resolve_export_directory(game_root: &Path, output_dir: Option<&str>) -> PathBuf {
    // 空输入使用默认目录，用户选中的合法空白字符必须作为路径原文保留。
    output_dir
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| game_root.join("exports"))
}

fn export_minecraft_version(json: &serde_json::Value) -> Result<String, String> {
    let version = infer_mc_version(json);
    if version == "unknown" {
        return Err("实例配置缺少 Minecraft 版本".to_string());
    }
    Ok(version)
}

fn resolve_export_loader(
    json: &serde_json::Value,
    instance_name: &str,
) -> Result<(String, String), String> {
    let (mut loader_type, mut version) = detect_loader(json, instance_name);
    if loader_type == "vanilla" {
        // 自定义版本可显式声明 Loader，旧文件中可能没有可供推断的 Maven 坐标。
        if let Some(kind) = json["loader"]["type"]
            .as_str()
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
        {
            loader_type = kind.to_ascii_lowercase();
            version = json["loader"]["version"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string();
        }
    }
    crate::modpack::validate_declared_loader_version(&loader_type, &version)?;
    Ok((loader_type, version))
}

fn export_candidate_path(path: &Path, index: u32) -> PathBuf {
    if index == 1 {
        return path.to_path_buf();
    }
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!("-{}", index));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

fn normalize_format(format: &str) -> String {
    format.trim().to_lowercase().replace(['.', ' '], "")
}

fn export_loader_version(loader_type: &str, mc_version: &str, loader_version: &str) -> String {
    match loader_type {
        // Forge 系坐标常带 MC 版本前缀，导出清单只写 Loader 版本。
        "forge" | "neoforge" => strip_mc_version_prefix(mc_version, loader_version).to_string(),
        _ => loader_version.to_string(),
    }
}

fn strip_mc_version_prefix<'a>(mc_version: &str, loader_version: &'a str) -> &'a str {
    loader_version
        .strip_prefix(mc_version)
        .and_then(|rest| rest.strip_prefix('-'))
        .unwrap_or(loader_version)
}

fn mr_loader_key(loader: &str) -> &str {
    match loader {
        "fabric" => "fabric-loader",
        "quilt" => "quilt-loader",
        "neoforge" => "neoforge",
        "forge" => "forge",
        _ => loader,
    }
}

fn cf_loader_key(loader: &str) -> &str {
    match loader {
        "neoforge" => "neoforge",
        "fabric" => "fabric",
        "quilt" => "quilt",
        "forge" => "forge",
        _ => loader,
    }
}

fn is_curseforge_whitespace(byte: u8) -> bool {
    matches!(byte, 9 | 10 | 13 | 32)
}

struct CurseForgeMurmur2 {
    hash: u32,
    tail: [u8; 4],
    tail_len: usize,
}

impl CurseForgeMurmur2 {
    const M: u32 = 0x5bd1e995;
    const R: u32 = 24;

    fn new(normalized_len: u64) -> Self {
        Self {
            hash: 1u32 ^ normalized_len as u32,
            tail: [0; 4],
            tail_len: 0,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.tail[self.tail_len] = byte;
            self.tail_len += 1;
            if self.tail_len == self.tail.len() {
                self.mix_tail();
            }
        }
    }

    fn update_filtered(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if !is_curseforge_whitespace(byte) {
                self.update(std::slice::from_ref(&byte));
            }
        }
    }

    fn mix_tail(&mut self) {
        let mut value = (self.tail[0] as u32)
            | ((self.tail[1] as u32) << 8)
            | ((self.tail[2] as u32) << 16)
            | ((self.tail[3] as u32) << 24);
        value = value.wrapping_mul(Self::M);
        value ^= value >> Self::R;
        value = value.wrapping_mul(Self::M);
        self.hash = self.hash.wrapping_mul(Self::M);
        self.hash ^= value;
        self.tail_len = 0;
    }

    fn finish(mut self) -> u32 {
        match self.tail_len {
            3 => {
                self.hash ^= (self.tail[2] as u32) << 16;
                self.hash ^= (self.tail[1] as u32) << 8;
                self.hash ^= self.tail[0] as u32;
                self.hash = self.hash.wrapping_mul(Self::M);
            }
            2 => {
                self.hash ^= (self.tail[1] as u32) << 8;
                self.hash ^= self.tail[0] as u32;
                self.hash = self.hash.wrapping_mul(Self::M);
            }
            1 => {
                self.hash ^= self.tail[0] as u32;
                self.hash = self.hash.wrapping_mul(Self::M);
            }
            _ => {}
        }

        self.hash ^= self.hash >> 13;
        self.hash = self.hash.wrapping_mul(Self::M);
        self.hash ^= self.hash >> 15;
        self.hash
    }
}

#[cfg(test)]
fn curseforge_murmur2(data: &[u8]) -> u32 {
    let mut hasher = CurseForgeMurmur2::new(data.len() as u64);
    hasher.update(data);
    hasher.finish()
}
