use super::{
    copy_local_library_if_valid, download_loader_installer, existing_file_ok,
    installer_generated_client_library, make_emitter, maven_name_to_path, merge_libraries,
    parallel_install_libraries, safe_maven_path, LoaderDownloadTask,
};
use crate::instance::{libraries_dir, version_jar_path};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::Emitter;

const NEOFORGE_MAVEN: &str = "https://maven.neoforged.net/releases";
pub(super) const RUNTIME_METADATA: &str = "oaoiNeoForgeRuntime";

pub(crate) fn neoforge_installer_url(
    mc_version: &str,
    loader_version: &str,
) -> Result<String, String> {
    let (artifact, version) = neoforge_installer_maven(mc_version, loader_version)?;
    Ok(format!(
        "{NEOFORGE_MAVEN}/net/neoforged/{}/{}/{}-{}-installer.jar",
        artifact, version, artifact, version
    ))
}

pub(super) fn neoforge_installer_maven(
    mc_version: &str,
    loader_version: &str,
) -> Result<(&'static str, String), String> {
    let loader_version = loader_version.trim();
    if loader_version.is_empty() {
        return Err("NeoForge 版本不能为空".to_string());
    }
    // 1.20.1 的清单允许短版本，Maven 则仍使用 forge 制品和完整的 MC 前缀。
    if !valid_neoforge_version(loader_version) {
        return Err("NeoForge 版本号包含非法字符".to_string());
    }
    if mc_version == "1.20.1" {
        let short = loader_version
            .strip_prefix("1.20.1-")
            .unwrap_or(loader_version);
        if !short.starts_with("47.") {
            return Err(format!(
                "NeoForge {} 不适用于 Minecraft 1.20.1",
                loader_version
            ));
        }
        Ok(("forge", format!("1.20.1-{}", short)))
    } else {
        if !crate::versions::neoforge::neoforge_version_matches(mc_version, loader_version) {
            return Err(format!(
                "NeoForge {} 不适用于 Minecraft {}",
                loader_version, mc_version
            ));
        }
        Ok(("neoforge", loader_version.to_string()))
    }
}

fn valid_neoforge_version(version: &str) -> bool {
    !version.is_empty()
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
}

fn patched_client_coordinate(version: &str) -> String {
    format!("net.neoforged:minecraft-client-patched:{version}")
}

fn universal_coordinate(version: &str) -> String {
    format!("net.neoforged:neoforge:{version}:universal")
}

fn runtime_file_size(path: &Path) -> Result<Option<u64>, String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    match path.metadata() {
        Ok(metadata) => Ok((metadata.is_file() && metadata.len() > 0).then_some(metadata.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "读取 NeoForge 运行库失败 {}: {error}",
            path.display()
        )),
    }
}

fn runtime_archive_content_sha1(path: &Path, cancel: Option<&AtomicBool>) -> Option<String> {
    use sha1_smol::Sha1;
    use std::collections::BTreeMap;
    use std::io::Read;

    let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
    if cancelled() {
        return None;
    }
    let file = crate::downloader::fs::open_stable_read(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut remaining = super::MAX_INSTALLER_ENTRY_SIZE;
    let mut entries = BTreeMap::new();
    let mut buffer = [0; 64 * 1024];
    for index in 0..archive.len() {
        if cancelled() {
            return None;
        }
        let member = archive.by_index(index).ok()?;
        let name = member.name_raw().to_vec();
        let is_directory = member.is_dir();
        let size = member.size();
        remaining = remaining.checked_sub(size)?;
        // 多读一个字节，确认 EOF 时 ZIP 读取器已校验条目的 CRC。
        let mut member = member.take(size + 1);
        let mut sha1 = Sha1::new();
        let mut read = 0;
        loop {
            if cancelled() {
                return None;
            }
            let len = member.read(&mut buffer).ok()?;
            if len == 0 {
                break;
            }
            sha1.update(&buffer[..len]);
            read += len as u64;
        }
        if read != size || (!is_directory && entries.insert(name, (size, sha1.digest())).is_some())
        {
            return None;
        }
    }
    if entries.is_empty() {
        return None;
    }
    // 同版本补丁客户端由所有实例共用，重打包时压缩数据和时间戳可能变化。
    let mut sha1 = Sha1::new();
    for (name, (size, digest)) in entries {
        if cancelled() {
            return None;
        }
        sha1.update(&(name.len() as u64).to_le_bytes());
        sha1.update(&name);
        sha1.update(&size.to_le_bytes());
        sha1.update(digest.to_string().as_bytes());
    }
    Some(sha1.digest().to_string())
}

fn patched_client_file(version: &str, libraries: &Path) -> Result<(PathBuf, u64), String> {
    let relative = safe_maven_path(&maven_name_to_path(&patched_client_coordinate(version)))?;
    let path = libraries.join(relative);
    let Some(size) = runtime_file_size(&path)? else {
        return Err(format!(
            "缺少 NeoForge {version} 安装生成的客户端，请重新安装该版本的 NeoForge: {}",
            path.display()
        ));
    };
    Ok((path, size))
}

fn damaged_patched_client(version: &str, path: &Path) -> String {
    format!(
        "NeoForge {version} 安装生成的客户端已损坏，请重新安装该版本的 NeoForge: {}",
        path.display()
    )
}

fn require_patched_client(
    version: &str,
    libraries: &Path,
    metadata: Option<&Value>,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let (path, size) = patched_client_file(version, libraries)?;
    let expected_size = metadata.and_then(|value| value["patchedSize"].as_u64());
    let expected_sha1 = metadata
        .and_then(|value| value["patchedSha1"].as_str())
        .filter(|digest| super::is_sha1_digest(digest));
    let size_matches = expected_size.is_none_or(|expected| size == expected);
    if let Some(expected) = expected_sha1.filter(|_| size_matches) {
        if crate::downloader::fs::stable_sha1_matches(&path, expected_size, expected, cancel)? {
            return Ok(());
        }
    }
    let expected_content_sha1 = metadata
        .and_then(|value| value["patchedContentSha1"].as_str())
        .filter(|digest| super::is_sha1_digest(digest));
    let valid =
        runtime_archive_content_sha1(&path, cancel).is_some_and(
            |digest| match expected_content_sha1 {
                Some(expected) => digest.eq_ignore_ascii_case(expected),
                None => expected_sha1.is_none() && size_matches,
            },
        );
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err("用户取消 NeoForge 运行库检查".into());
    }
    if valid {
        Ok(())
    } else {
        Err(damaged_patched_client(version, &path))
    }
}

fn save_runtime_metadata(
    profile: &Value,
    version: &str,
    libraries: &Path,
    version_json: &mut Value,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let version = version.trim();
    let patched = format!("[{}]", patched_client_coordinate(version));
    if profile["data"]["PATCHED"]["client"].as_str() != Some(patched.as_str()) {
        return Ok(());
    }
    let (patched_client, patched_size) = patched_client_file(version, libraries)?;
    // 解压条目和读取整个文件分别计算摘要，两次读取都要响应安装取消。
    let patched_content_sha1 = runtime_archive_content_sha1(&patched_client, Some(cancel));
    if cancel.load(Ordering::Relaxed) {
        return Err("用户取消安装".to_string());
    }
    let patched_content_sha1 =
        patched_content_sha1.ok_or_else(|| damaged_patched_client(version, &patched_client))?;
    let patched_sha1 = crate::downloader::fs::hash_file_sha1_with_cancel(&patched_client, cancel);
    if cancel.load(Ordering::Relaxed) {
        return Err("用户取消安装".to_string());
    }
    let patched_sha1 = patched_sha1?;
    let coordinate = universal_coordinate(version);
    let relative = safe_maven_path(&maven_name_to_path(&coordinate))?;
    if runtime_file_size(&libraries.join(relative))?.is_none() {
        return Err(format!("NeoForge 安装缺少启动所需的运行库: {coordinate}"));
    }
    let artifact = profile["libraries"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|library| library["name"].as_str() == Some(coordinate.as_str()))
        .map(|library| &library["downloads"]["artifact"]);
    // 由 FML 从共享目录自行载入的库独立于启动器构造的类路径。
    version_json[RUNTIME_METADATA] = serde_json::json!({
        "version": version,
        "patchedSha1": patched_sha1,
        "patchedSize": patched_size,
        "patchedContentSha1": patched_content_sha1,
        "universalSha1": artifact
            .and_then(|artifact| artifact["sha1"].as_str())
            .filter(|value| super::is_sha1_digest(value)),
        "universalSize": artifact
            .and_then(|artifact| artifact["size"].as_u64())
            .filter(|size| *size > 0),
    });
    Ok(())
}

fn historical_patched_layout(version_json: &Value, version: &str) -> bool {
    if version_json["mainClass"].as_str() != Some("net.neoforged.fml.startup.Client") {
        return false;
    }
    let mut parts = version.split('.');
    let major = parts.next().and_then(|part| part.parse::<u32>().ok());
    let minor = parts.next().and_then(|part| part.parse::<u32>().ok());
    match (major, minor) {
        // 官方 21.10.36-beta 仍生成 neoforge:...:client，21.10.37-beta 起改用独立客户端。
        (Some(21), Some(10)) => parts
            .next()
            .and_then(|part| part.split('-').next()?.parse::<u32>().ok())
            .is_some_and(|release| release >= 37),
        (Some(21), Some(11)) | (Some(26), Some(1..=3)) => true,
        _ => false,
    }
}

fn launch_runtime_metadata(version_json: &Value) -> Option<(&str, Option<&Value>)> {
    let game_argument_version = version_json["arguments"]["game"]
        .as_array()
        .and_then(|args| {
            args.windows(2).rev().find_map(|pair| {
                (pair[0].as_str() == Some("--fml.neoForgeVersion"))
                    .then(|| pair[1].as_str())
                    .flatten()
            })
        });
    let version = game_argument_version.or_else(|| version_json["loader"]["version"].as_str())?;
    let metadata = &version_json[RUNTIME_METADATA];
    let recorded = metadata["version"].as_str() == Some(version);
    if !valid_neoforge_version(version)
        || !(recorded || historical_patched_layout(version_json, version))
    {
        return None;
    }
    Some((version, recorded.then_some(metadata)))
}

pub(crate) fn neoforge_launch_runtime_paths(
    version_json: &Value,
    libraries: &Path,
) -> Result<Vec<PathBuf>, String> {
    let Some((version, _)) = launch_runtime_metadata(version_json) else {
        return Ok(Vec::new());
    };
    // 运行时自行加载的两个文件也属于本次启动使用的共享库。
    [patched_client_coordinate(version), universal_coordinate(version)]
        .into_iter()
        .map(|coordinate| safe_maven_path(&maven_name_to_path(&coordinate))
            .map(|relative| libraries.join(relative)))
        .collect()
}

pub(crate) fn neoforge_runtime_repairs(
    version_json: &Value,
    libraries: &Path,
    cancel_name: Option<&str>,
) -> Result<Vec<LoaderDownloadTask>, String> {
    let Some((version, metadata)) = launch_runtime_metadata(version_json) else {
        return Ok(Vec::new());
    };
    let check_cancel = || {
        if super::is_download_cancelled(cancel_name) {
            Err("用户取消 NeoForge 运行库检查".into())
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let cancel = cancel_name.and_then(crate::instance::install_cancel_flag);
    let cancel = cancel.as_deref();
    require_patched_client(version, libraries, metadata, cancel)?;
    let relative = maven_name_to_path(&universal_coordinate(version));
    let destination = libraries.join(safe_maven_path(&relative)?);
    let expected_sha1 = metadata
        .and_then(|metadata| {
            metadata["universalSha1"]
                .as_str()
                .filter(|value| super::is_sha1_digest(value))
        });
    let expected_size = metadata
        .and_then(|metadata| metadata["universalSize"].as_u64().filter(|size| *size > 0));
    let verify = |path: &Path| {
        check_cancel()?;
        let size_matches = runtime_file_size(path)?
            .is_some_and(|size| expected_size.is_none_or(|expected| size == expected));
        if !size_matches {
            return Ok(false);
        }
        let valid = match expected_sha1 {
            Some(expected) => crate::downloader::fs::stable_sha1_matches(path, expected_size, expected, cancel)?,
            None => runtime_archive_content_sha1(path, cancel).is_some(),
        };
        check_cancel()?;
        Ok(valid)
    };
    if super::vanilla::reuse_launch_replacement(
        &destination, expected_sha1.is_some(), check_cancel, &verify,
    )? || verify(&destination)? {
        return Ok(Vec::new());
    }

    let url = format!("{NEOFORGE_MAVEN}/{relative}");
    let sha1 = match expected_sha1 {
        Some(sha1) => sha1.to_owned(),
        None => {
            // 旧实例没有安装器保存的摘要，修复前从官方 Maven 读取。
            let data = super::fetch_install_bytes(
                &format!("{url}.sha1"),
                cancel_name,
                Duration::from_secs(8),
                1024,
            )?;
            std::str::from_utf8(&data)
                .ok()
                .and_then(|value| value.split_whitespace().next())
                .filter(|value| super::is_sha1_digest(value))
                .ok_or("NeoForge 运行库官方摘要无效")?
                .to_owned()
        }
    };
    Ok(vec![(url, destination, Some(sha1), expected_size)])
}

pub fn install_neoforge_with_task_names(
    app_handle: &tauri::AppHandle,
    progress_name: &str,
    version_name: &str,
    cancel_name: &str,
    mc_version: &str,
    loader_version: &str,
    game_dir: &std::path::Path,
    inst_dir: &std::path::Path,
    _http: &reqwest::blocking::Client,
    resolve_java: impl FnOnce() -> Result<String, String>,
    use_mirror: bool,
    ver_json: &mut serde_json::Value,
    client_status: &std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, progress_name, cancel_name);
    emit(
        "neoforge",
        0,
        1,
        &format!("处理 NeoForge {}...", loader_version),
    );

    let libs_dir = libraries_dir(game_dir);
    emit("neoforge", 0, 100, "等待同一依赖库目录的其他安装器...");
    let _forge_guard = super::lock_forge_installation(&libs_dir, cancel_name)?;
    super::recover_processor_publication(&libs_dir, Some(cancel_name))?;

    let installer_url = neoforge_installer_url(mc_version, loader_version)?;
    let staging = super::LoaderInstallerStaging::create(inst_dir)?;
    let installer_path = staging.directory.join("installer.jar");

    emit("neoforge-installer", 0, 1, "下载并校验 NeoForge 安装器...");
    let temp_dir = staging.directory.join("unpacked");
    let progress_app = app_handle.clone();
    let progress_instance = progress_name.to_string();
    let progress_id = super::progress_task_id(cancel_name);
    let (parsed_nf, install_profile, installer_guard) = download_loader_installer(
        &installer_url,
        &installer_path,
        &temp_dir,
        "NeoForge",
        mc_version,
        loader_version,
        use_mirror,
        cancel_name,
        move |downloaded, total| {
            let total = total.unwrap_or_else(|| downloaded.max(1)).max(1);
            let _ = progress_app.emit(
                "install-progress",
                serde_json::json!({
                    "name": progress_instance,
                    "task_id": progress_id,
                    "stage": "neoforge-installer",
                    "current": downloaded.min(usize::MAX as u64) as usize,
                    "total": total.min(usize::MAX as u64) as usize,
                    "detail": "下载并校验 NeoForge 安装器..."
                }),
            );
        },
    )
    .map_err(|e| format!("准备 NeoForge 安装器失败: {}", e))?;
    emit("neoforge-installer", 1, 1, "NeoForge 安装器已校验并解压");

    emit("neoforge", 30, 100, "下载 NeoForge 依赖库...");
    std::fs::create_dir_all(&libs_dir)
        .map_err(|e| format!("创建 NeoForge 依赖库目录失败: {}", e))?;

    let mut all_libs: Vec<serde_json::Value> = Vec::new();
    if let Some(libs) = parsed_nf["libraries"].as_array() {
        all_libs.extend(libs.clone());
    }
    if let Some(ref profile) = install_profile {
        if let Some(libs) = profile["libraries"].as_array() {
            all_libs.extend(libs.clone());
        }
    }

    let total_libs = all_libs.len();
    let mut download_tasks: Vec<LoaderDownloadTask> = Vec::new();
    let mut declared_libraries = Vec::new();
    let mut generated_libs: Vec<(String, std::path::PathBuf)> = Vec::new();

    for (index, lib) in all_libs.iter().enumerate() {
        if crate::instance::is_cancelled(cancel_name) {
            return Err("用户取消安装".to_string());
        }
        if !super::library_rules_value_allowed(lib.get("rules")) {
            continue;
        }
        let lib_name = lib["name"].as_str().unwrap_or("");

        let (rel_path, artifact_url, sha1, expected_size) =
            if let Some(artifact) = lib["downloads"]["artifact"].as_object() {
                let path = artifact
                    .get("path")
                    .and_then(|p| p.as_str())
                    .unwrap_or("")
                    .to_string();
                let url = artifact
                    .get("url")
                    .and_then(|u| u.as_str())
                    .unwrap_or("")
                    .to_string();
                let sha1 = artifact
                    .get("sha1")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let size = artifact.get("size").and_then(|size| size.as_u64());
                (path, url, sha1, size)
            } else if !lib_name.is_empty() {
                let path = maven_name_to_path(lib_name);
                let url_base = lib
                    .get("url")
                    .and_then(|u| u.as_str())
                    .unwrap_or(NEOFORGE_MAVEN);
                let url = format!("{}/{}", url_base.trim_end_matches('/'), path);
                let sha1 = lib
                    .get("sha1")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let size = lib.get("size").and_then(|size| size.as_u64());
                (path, url, sha1, size)
            } else {
                continue;
            };

        if rel_path.is_empty() {
            continue;
        }
        let Ok(rel_path_buf) = safe_maven_path(&rel_path) else {
            eprintln!("[neoforge] skip unsafe library path: {}", rel_path);
            continue;
        };
        let dest = libs_dir.join(&rel_path_buf);
        declared_libraries.push((
            index + 1, lib_name, rel_path_buf, (artifact_url, dest, sha1, expected_size),
        ));
    }

    // 在复制本地库前核对两个清单，包括已经存在的依赖。
    let groups = super::dedupe_loader_download_tasks(
        declared_libraries.iter().map(|(_, _, _, task)| task.clone()).collect(),
    )?;
    let destination_key = crate::downloader::manager::destination_key;
    let checks = groups.iter().map(|(_, dest, sha1, size)| {
        (destination_key(dest), (sha1.as_deref(), *size))
    }).collect::<std::collections::HashMap<_, _>>();
    let mut prepared = std::collections::HashSet::new();
    let mut generated = std::collections::HashMap::new();
    for (scanned, lib_name, rel_path_buf, (_, dest, _, _)) in declared_libraries {
        if crate::instance::is_cancelled(cancel_name) {
            return Err("用户取消安装".to_string());
        }
        let key = destination_key(&dest);
        if prepared.contains(&key) {
            continue;
        }
        let (sha1, expected_size) = checks.get(&key).copied().ok_or_else(|| {
            format!("NeoForge 依赖库路径已变化: {}", dest.display())
        })?;
        if sha1.is_some() && existing_file_ok(&dest, sha1, expected_size) {
            prepared.insert(key);
            continue;
        }

        let local_maven = temp_dir.join("maven").join(&rel_path_buf);
        if local_maven.exists() {
            if copy_local_library_if_valid(
                &local_maven,
                &dest,
                sha1,
                expected_size,
                cancel_name,
            )? {
                prepared.insert(key);
                emit(
                    "neoforge",
                    30 + (scanned * 20 / total_libs.max(1)),
                    100,
                    &format!("复制本地库 {}/{}", scanned, total_libs),
                );
                continue;
            }
        }

        if installer_generated_client_library(lib_name) {
            generated.entry(key).or_insert(lib_name);
        }
    }
    // 安装器内置副本和联网任务使用同一组校验信息及其来源。
    for (urls, dest, sha1, size) in groups {
        let key = destination_key(&dest);
        if prepared.contains(&key) {
            continue;
        }
        if !urls.is_empty() {
            download_tasks.extend(urls.into_iter().map(|url| (url, dest.clone(), sha1.clone(), size)));
        } else if let Some(lib_name) = generated.get(&key) {
            generated_libs.push((lib_name.to_string(), dest));
        } else {
            return Err(format!("NeoForge 库缺少下载地址: {}", dest.display()));
        }
    }
    if !download_tasks.is_empty() {
        let total = download_tasks.len();
        emit(
            "neoforge-libs",
            0,
            total,
            &format!("并行下载 {} 个 NeoForge 依赖库...", total),
        );
        let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app_clone = app_handle.clone();
        let done_reporter = done.clone();
        let inst_name_copy = progress_name.to_string();
        let task_id = super::progress_task_id(cancel_name);
        let reporter = std::thread::Builder::new()
            .spawn(move || loop {
                let finished = done_reporter.load(std::sync::atomic::Ordering::Relaxed);
                let _ = app_clone.emit(
                    "install-progress",
                    serde_json::json!({
                        "name": inst_name_copy,
                        "task_id": task_id,
                        "stage": "neoforge-libs",
                        "current": finished,
                        "total": total,
                        "detail": format!("NeoForge 依赖库 {}/{}", finished, total)
                    }),
                );
                if finished >= total {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            })
            .map_err(|error| format!("创建 NeoForge 安装进度线程失败: {error}"))?;
        let result = parallel_install_libraries(app_handle, download_tasks, &done, 32, use_mirror, cancel_name);
        let _ = reporter.join();
        result.map_err(|e| format!("NeoForge 依赖库下载失败: {}", e))?;
        emit("neoforge-libs", total, total, "NeoForge 依赖库下载完成");
    }

    // 处理器共用暂存事务，整条链通过后才发布共享库。
    if let Some(ref profile) = install_profile {
        let client_jar = version_jar_path(inst_dir, version_name);
        emit("neoforge", 70, 100, "校验并准备处理器...");
        super::processors::run_client_processors(
            profile,
            &all_libs,
            &libs_dir,
            &client_jar,
            &installer_path,
            &temp_dir,
            inst_dir,
            mc_version,
            |_| resolve_java(),
            cancel_name,
            "NeoForge",
            &mut generated_libs,
            client_status,
            |index, total, reused| {
                emit(
                    "neoforge",
                    70 + (index * 25 / total.max(1)),
                    100,
                    &if reused {
                        "已复用校验通过的处理器输出".to_string()
                    } else {
                        format!("执行处理器 {}/{}...", index + 1, total)
                    },
                );
            },
        )?;
    }
    for (lib_name, dest) in &generated_libs {
        if !dest.exists() {
            return Err(format!(
                "NeoForge processor 未生成库: {} ({})",
                lib_name,
                dest.display()
            ));
        }
    }
    if let Some(profile) = install_profile.as_ref() {
        let cancel = crate::instance::install_cancel_flag(cancel_name);
        let no_cancel = AtomicBool::new(false);
        save_runtime_metadata(
            profile,
            loader_version,
            &libs_dir,
            ver_json,
            cancel.as_deref().unwrap_or(&no_cancel),
        )?;
    }

    emit("neoforge", 95, 100, "合并 NeoForge 配置...");

    if let Some(main_class) = parsed_nf["mainClass"].as_str() {
        ver_json["mainClass"] = serde_json::Value::String(main_class.to_string());
    }

    if let Some(nf_libs) = parsed_nf["libraries"].as_array() {
        if let Some(existing_libs) = ver_json["libraries"].as_array_mut() {
            merge_libraries(existing_libs, nf_libs);
        }
    }

    let nf_args = &parsed_nf["arguments"];
    if !nf_args.is_null() {
        let mut base_jvm = vec![];
        let mut base_game = vec![];
        if let Some(existing) = ver_json["arguments"]["jvm"].as_array() {
            base_jvm.extend(existing.clone());
        }
        if let Some(existing) = ver_json["arguments"]["game"].as_array() {
            base_game.extend(existing.clone());
        }
        if let Some(f_jvm) = nf_args["jvm"].as_array() {
            base_jvm.extend(f_jvm.clone());
        }
        if let Some(f_game) = nf_args["game"].as_array() {
            base_game.extend(f_game.clone());
        }
        if !base_jvm.is_empty() || !base_game.is_empty() {
            ver_json["arguments"] = serde_json::json!({
                "jvm": base_jvm,
                "game": base_game
            });
        }
    }

    ver_json["loader"] = serde_json::json!({
        "type": "neoforge",
        "version": loader_version
    });

    emit("neoforge", 100, 100, "NeoForge 安装完成");
    drop(installer_guard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 新版运行库修复不依赖游戏类路径清单() {
        let root = std::env::temp_dir().join(format!(
            "oaoi-neoforge-runtime-{:032x}",
            rand::random::<u128>()
        ));
        let version = "26.3.0.95";
        let patched = root.join(maven_name_to_path(&patched_client_coordinate(version)));
        let universal_relative = maven_name_to_path(&universal_coordinate(version));
        let universal = root.join(&universal_relative);
        let mut json = serde_json::json!({
            "mainClass": "net.neoforged.fml.startup.Client",
            "arguments": {"game": ["--fml.neoForgeVersion", version]},
        });
        assert!(neoforge_runtime_repairs(&json, &root, None)
            .unwrap_err()
            .contains("重新安装"));
        use std::io::Write;
        let write_jar = |path: &Path, name, contents: &[u8], method| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
            writer
                .start_file(
                    name,
                    zip::write::SimpleFileOptions::default().compression_method(method),
                )
                .unwrap();
            writer.write_all(contents).unwrap();
            drop(writer.finish().unwrap());
        };
        write_jar(
            &patched,
            "Client.class",
            b"patched client",
            zip::CompressionMethod::Stored,
        );
        write_jar(
            &universal,
            "Universal.class",
            b"official universal",
            zip::CompressionMethod::Stored,
        );
        assert!(neoforge_runtime_repairs(&json, &root, None).unwrap().is_empty());
        let universal_contents = std::fs::read(&universal).unwrap();
        let digest = sha1_smol::Sha1::from(&universal_contents)
            .digest()
            .to_string();

        let profile = serde_json::json!({
            "data": {"PATCHED": {"client": format!("[{}]", patched_client_coordinate(version))}},
            "libraries": [{
                "name": universal_coordinate(version),
                "downloads": {"artifact": {"sha1": digest, "size": universal_contents.len()}}
            }]
        });
        let mut loader = super::super::empty_loader_json();
        let cancel = AtomicBool::new(true);
        assert!(
            save_runtime_metadata(&profile, version, &root, &mut loader, &cancel)
                .unwrap_err()
                .contains("取消")
        );
        assert!(loader.get(RUNTIME_METADATA).is_none());
        cancel.store(false, Ordering::Relaxed);
        save_runtime_metadata(&profile, version, &root, &mut loader, &cancel).unwrap();
        super::super::merge_loader_install_result(&mut json, &loader).unwrap();
        crate::instance::strip_launcher_private_version_fields(&mut json);
        assert_eq!(json[RUNTIME_METADATA]["universalSha1"], digest);
        let patched_contents = std::fs::read(&patched).unwrap();
        assert_eq!(
            json[RUNTIME_METADATA]["patchedSize"],
            patched_contents.len() as u64
        );
        assert_eq!(
            json[RUNTIME_METADATA]["patchedSha1"],
            crate::downloader::fs::hash_file_sha1(&patched).unwrap()
        );
        let mut legacy = json.clone();
        let old_metadata = legacy[RUNTIME_METADATA].as_object_mut().unwrap();
        old_metadata.remove("patchedSha1");
        old_metadata.remove("patchedSize");
        old_metadata.remove("patchedContentSha1");
        old_metadata.remove("universalSha1");
        let backup = crate::downloader::fs::replacement_backup_path(&universal);
        std::fs::write(&backup, b"previous archive").unwrap();
        assert!(neoforge_runtime_repairs(&legacy, &root, None).unwrap().is_empty());
        assert_eq!(std::fs::read(&backup).unwrap(), b"previous archive");
        std::fs::remove_file(backup).unwrap();
        assert!(require_patched_client(version, &root, None, Some(&AtomicBool::new(true)))
            .unwrap_err()
            .contains("取消"));

        let mut damaged_client = patched_contents.clone();
        let payload_at = damaged_client
            .windows(b"patched client".len())
            .position(|bytes| bytes == b"patched client")
            .unwrap();
        damaged_client[payload_at] ^= 1;
        std::fs::write(&patched, &damaged_client).unwrap();
        for incomplete in [&json, &legacy] {
            assert!(neoforge_runtime_repairs(incomplete, &root, None)
                .unwrap_err()
                .contains("客户端已损坏"));
        }
        std::fs::write(&patched, &patched_contents[..patched_contents.len() - 8]).unwrap();
        assert!(neoforge_runtime_repairs(&legacy, &root, None)
            .unwrap_err()
            .contains("重新安装"));
        write_jar(
            &patched,
            "Client.class",
            b"patched client",
            zip::CompressionMethod::Deflated,
        );
        assert_ne!(std::fs::read(&patched).unwrap(), patched_contents);
        assert!(neoforge_runtime_repairs(&json, &root, None).unwrap().is_empty());
        let mut corrupted = universal_contents.clone();
        let payload_at = corrupted
            .windows(b"official universal".len())
            .position(|bytes| bytes == b"official universal")
            .unwrap();
        corrupted[payload_at] ^= 1;
        std::fs::write(&universal, corrupted).unwrap();
        assert!(runtime_archive_content_sha1(&universal, None).is_none());
        assert_eq!(
            neoforge_runtime_repairs(&json, &root, None).unwrap(),
            [(
                format!("{NEOFORGE_MAVEN}/{universal_relative}"),
                universal.clone(),
                Some(digest),
                Some(universal_contents.len() as u64)
            )]
        );
        std::fs::write(&universal, universal_contents).unwrap();
        assert!(neoforge_runtime_repairs(&json, &root, None).unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 旧版游戏无需新版客户端补丁制品() {
        let json = serde_json::json!({
            "mainClass": "net.neoforged.fml.startup.Client",
            "loader": {"type":"neoforge", "version":"21.9.16-beta"},
        });
        assert!(neoforge_runtime_repairs(&json, Path::new("unused"), None)
            .unwrap()
            .is_empty());
        assert!(!historical_patched_layout(&json, "21.10.36-beta"));
        assert!(historical_patched_layout(&json, "21.10.37-beta"));
        assert!(historical_patched_layout(&json, "21.11.0-beta"));
    }

    #[test]
    fn neoforge_拒绝与目标游戏不一致的安装器配置() {
        use crate::installer::{validate_installer_game_version, ArchiveCandidateError};
        let version = serde_json::json!({"inheritsFrom":"26.1", "mainClass":"example.Main"});
        let correct_profile = serde_json::json!({"minecraft":"26.1"});
        let wrong_profile = serde_json::json!({"minecraft":"26.1.2"});
        validate_installer_game_version(&version, Some(&correct_profile), "NeoForge", "26.1")
            .unwrap();
        assert!(matches!(
            validate_installer_game_version(&version, Some(&wrong_profile), "NeoForge", "26.1"),
            Err(ArchiveCandidateError::Invalid(_)),
        ));
    }

    #[test]
    fn 旧版neoforge短版本与完整坐标解析到同一安装器() {
        let expected = "https://maven.neoforged.net/releases/net/neoforged/forge/1.20.1-47.1.106/forge-1.20.1-47.1.106-installer.jar";
        for version in ["47.1.106", "1.20.1-47.1.106"] {
            assert_eq!(neoforge_installer_url("1.20.1", version).unwrap(), expected);
        }
        assert_eq!(
            neoforge_installer_url("1.21.1", "21.1.100").unwrap(),
            "https://maven.neoforged.net/releases/net/neoforged/neoforge/21.1.100/neoforge-21.1.100-installer.jar"
        );
        assert_eq!(
            neoforge_installer_url("1.20.2", "20.2.86-beta").unwrap(),
            "https://maven.neoforged.net/releases/net/neoforged/neoforge/20.2.86-beta/neoforge-20.2.86-beta-installer.jar"
        );
        for (mc, version) in [
            ("1.20.1", ""),
            ("1.20.1", "21.1.100"),
            ("1.20.1", "1.20.2-20.2.86"),
            ("1.20.2", "1.20.1-47.1.106"),
            ("26.1", "26.1.2.6-beta"),
            ("26.1.2", "26.1.0.19-beta"),
        ] {
            assert!(
                neoforge_installer_url(mc, version).is_err(),
                "{mc}: {version}"
            );
        }
    }

    #[test]
    fn neoforge快照和预发布安装器必须精确匹配() {
        let snapshot = "26.1.0.0-alpha.6+snapshot-2";
        assert!(neoforge_installer_url("26.1-snapshot-2", snapshot).is_ok());
        assert!(neoforge_installer_url("26.1-snapshot-3", snapshot).is_err());
        assert!(neoforge_installer_url("26.1", snapshot).is_err());
        let prerelease = "26.1.0.0-alpha.15+pre-3";
        assert!(neoforge_installer_url("26.1-pre-3", prerelease).is_ok());
        for unsupported in ["26.1-pre-4", "26.1-snapshot-3", "26.1", "26.1.1-pre-3"] {
            assert!(neoforge_installer_url(unsupported, prerelease).is_err());
        }
    }
}
