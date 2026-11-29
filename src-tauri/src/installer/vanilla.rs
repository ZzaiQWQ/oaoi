use super::{make_emitter, maven_name_to_path, mirror_url, native_library_for_java_arch, safe_maven_path};
use crate::downloader::event::{DownloadEvent, DownloadOutcome};
use crate::downloader::{
    DownloadCandidate, DownloadEngineOptions, DownloadManager, DownloadRequest,
};
use crate::instance::{
    assets_dir, install_download_pool, libraries_dir, register_download_manager,
    resolved_assets_dir, safe_path_name, version_dir, version_jar_path, version_json_path,
    versions_dir,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

/// 元数据只取一次，Java 选择和基础资源安装共用同一版本要求。
pub(crate) fn fetch_vanilla_install_metadata(
    app_handle: &tauri::AppHandle,
    progress_name: &str,
    cancel_name: &str,
    mc_version: &str,
    use_mirror: bool,
) -> Result<serde_json::Value, String> {
    let emit = make_emitter(app_handle, progress_name, cancel_name);
    emit("meta", 0, 1, &format!("下载 {} 元数据...", mc_version));
    let json = fetch_vanilla_metadata_with(
        mc_version,
        use_mirror,
        |url, limit| {
            super::fetch_install_bytes(url, Some(cancel_name), Duration::from_secs(15), limit)
        },
        || crate::instance::is_cancelled(cancel_name),
    )?;
    emit("meta", 1, 1, "元数据下载完成");
    Ok(json)
}

fn fetch_manifest_version_metadata(
    version: &serde_json::Value,
    mc_version: &str,
    use_mirror: bool,
    fetch: &mut impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
    is_cancelled: &impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    let official = version["url"]
        .as_str()
        .ok_or("Mojang 官方清单缺少版本元数据地址")?;
    let digest = version["sha1"].as_str().filter(|hash| is_valid_sha1(hash));
    let candidates = vanilla_source_candidates(official, use_mirror, digest)?;
    let mut errors = Vec::new();
    for url in candidates {
        if is_cancelled() {
            return Err("用户取消安装".to_string());
        }
        let result = fetch(&url, 4 * 1024 * 1024).and_then(|bytes| {
            // 版本配置会决定 Java 版本、启动参数和客户端地址，解析前先验官方摘要。
            if let Some(expected) = digest {
                let actual = sha1_smol::Sha1::from(&bytes).digest().to_string();
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err("版本元数据与 Mojang 官方摘要不匹配".to_string());
                }
            }
            let json = serde_json::from_slice(&bytes)
                .map_err(|error| format!("解析版本元数据失败: {error}"))?;
            validate_version_metadata(json, mc_version)
        });
        match result {
            Ok(json) => return Ok(json),
            Err(error) if is_cancelled() => return Err(error),
            Err(error) => errors.push(format!("{url}: {error}")),
        }
    }
    Err(format!("获取版本信息失败: {}", errors.join(" | ")))
}

/// 优先复用已发布实例的官方客户端，缺少可复用副本时执行下载策略。
pub(crate) fn prepare_modpack_game_client(
    game_dir: &Path,
    inst_dir: &Path,
    name: &str,
    mc_version: &str,
    version_metadata: &serde_json::Value,
    cancel_name: &str,
    authorize_download: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    let check_cancel = || {
        if crate::instance::is_cancelled(cancel_name) {
            Err("用户取消安装".to_string())
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let client = required_client_download(version_metadata)?;
    let expected_size = client["size"].as_u64();
    if let Some(sha1) = client["sha1"].as_str().filter(|sha1| is_valid_sha1(sha1)) {
        let canonical_name = safe_path_name(mc_version, "Minecraft 版本")?;
        let canonical_dir = version_dir(game_dir, &canonical_name);
        let versions = versions_dir(game_dir);
        crate::downloader::fs::ensure_managed_path_safe(&versions)?;
        let other_names = std::fs::read_dir(versions)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| entry.path() != canonical_dir && entry.path() != inst_dir)
            .filter(|entry| {
                entry
                    .file_type()
                    .is_ok_and(|entry_type| entry_type.is_dir())
            })
            .filter_map(|entry| entry.file_name().into_string().ok());
        let target = version_jar_path(inst_dir, name);
        let cancel = crate::instance::install_cancel_flag(cancel_name)
            .unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        for candidate in std::iter::once(canonical_name).chain(other_names) {
            check_cancel()?;
            if safe_path_name(&candidate, "版本名").as_deref() != Ok(candidate.as_str()) {
                continue;
            }
            let directory = version_dir(game_dir, &candidate);
            let json = version_json_path(&directory, &candidate);
            if crate::instance::ensure_instance_published(&directory).is_err()
                || crate::downloader::fs::ensure_managed_path_safe(&json).is_err()
                || !json.is_file()
            {
                continue;
            }
            let source = version_jar_path(&directory, &candidate);
            let valid = crate::downloader::fs::existing_file_ok_with_cancel(
                &source,
                expected_size,
                Some(sha1),
                None,
                &cancel,
            );
            if !valid.unwrap_or(false) {
                check_cancel()?;
                continue;
            }

            let _target =
                crate::downloader::manager::lock_destinations([target.as_path()], check_cancel)?;
            let temporary = super::unique_temp_path(&target);
            match copy_install_file(&source, &temporary, check_cancel) {
                Ok(_) => {}
                Err(CopyInstallFileError::Source(error)) => {
                    check_cancel()?;
                    // 源实例可以在验证之后被删除或更新，继续尝试其他已安装实例。
                    eprintln!("[install] 跳过已变化的客户端来源: {error}");
                    continue;
                }
                Err(CopyInstallFileError::Local(error)) => return Err(error),
            }
            let copied = (|| -> Result<bool, String> {
                // 原实例可能在读取过程中改变，发布前核对副本的官方摘要和大小。
                if !crate::downloader::fs::existing_file_ok_with_cancel(
                    &temporary,
                    expected_size,
                    Some(sha1),
                    None,
                    &cancel,
                )? {
                    check_cancel()?;
                    return Ok(false);
                }
                check_cancel()?;
                crate::downloader::fs::ensure_managed_path_safe(&target)?;
                publish_file_to_vacant_name(&temporary, &target)
                    .map_err(|error| format!("发布已安装的客户端副本失败: {error}"))?;
                Ok(true)
            })();
            let _ = std::fs::remove_file(&temporary);
            if copied? {
                return Ok(true);
            }
        }
    }

    check_cancel()?;
    authorize_download()?;
    check_cancel()?;
    Ok(false)
}

fn required_client_download(version: &serde_json::Value) -> Result<&serde_json::Value, String> {
    version["downloads"]
        .get("client")
        .filter(|client| client.is_object())
        .ok_or_else(|| "版本 JSON 缺少 downloads.client".to_string())
}

pub(crate) fn validate_installed_client(
    jar_path: &Path,
    version: &serde_json::Value,
    cancel_name: Option<&str>,
) -> Result<(), String> {
    use crate::downloader::fs;
    let cancel = cancel_name.and_then(crate::instance::install_cancel_flag);
    let check_cancel = || {
        if cancel.as_deref().is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            Err("用户取消安装".to_string())
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let client = required_client_download(version)?;
    let mut jar = fs::open_stable_read(jar_path)?;
    let metadata = jar.metadata().map_err(|error| format!("读取版本 JAR 失败: {error}"))?;
    if metadata.len() == 0 {
        return Err("版本 JAR 为空或不是普通文件".to_string());
    }
    let expected_size = match client.get("size") {
        Some(size) => Some(
            size.as_u64()
                .filter(|size| *size > 0)
                .ok_or("版本客户端的官方大小无效")?,
        ),
        None => None,
    };
    let expected_sha1 = match client.get("sha1") {
        Some(sha1) => Some(
            sha1.as_str()
                .filter(|sha1| is_valid_sha1(sha1))
                .ok_or("版本客户端的官方 SHA-1 无效")?,
        ),
        None => None,
    };
    if expected_size.is_some_and(|size| size != metadata.len()) {
        return Err("版本 JAR 与官方大小不匹配".to_string());
    }
    if let Some(sha1) = expected_sha1 {
        if !fs::hash_reader_sha1(&mut jar, cancel.as_deref())?.eq_ignore_ascii_case(sha1) {
            return Err("版本 JAR 与官方 SHA-1 不匹配".to_string());
        }
    }
    if super::needs_library_jar_check(jar_path, expected_sha1) {
        fs::verify_jar_reader_integrity(&mut jar, jar_path, cancel.as_deref())?;
    }
    check_cancel()
}

#[cfg(windows)]
fn publish_file_to_vacant_name(source: &Path, target: &Path) -> std::io::Result<()> {
    crate::windows_paths::move_path_to_vacant_name(source, target)
}

#[cfg(not(windows))]
fn publish_file_to_vacant_name(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::hard_link(source, target)
}

pub(super) fn copy_to_new_file(
    source: &Path,
    target: &Path,
    check_cancel: impl FnMut() -> Result<(), String>,
) -> Result<u64, String> {
    copy_install_file(source, target, check_cancel).map_err(|error| match error {
        CopyInstallFileError::Source(message) | CopyInstallFileError::Local(message) => message,
    })
}

enum CopyInstallFileError {
    Source(String),
    Local(String),
}

fn copy_install_file(
    source: &Path,
    target: &Path,
    mut check_cancel: impl FnMut() -> Result<(), String>,
) -> Result<u64, CopyInstallFileError> {
    use std::io::{Read, Write};
    use CopyInstallFileError::{Local, Source};
    crate::downloader::fs::ensure_managed_path_safe(target).map_err(Local)?;
    // 稳定读句柄不需要在源目录创建锁文件，且复制过程中禁止写入或替换源文件。
    let mut input = crate::downloader::fs::open_stable_read(source).map_err(Source)?;
    let mut output = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(target)
        .map_err(|error| Local(format!("创建临时副本 {} 失败: {error}", target.display())))?;
    let copy = (|| {
        let mut buffer = [0; 64 * 1024];
        let mut copied = 0;
        loop {
            check_cancel().map_err(Local)?;
            let size = input.read(&mut buffer).map_err(|error| {
                Source(format!("读取源文件 {} 失败: {error}", source.display()))
            })?;
            if size == 0 {
                break;
            }
            output.write_all(&buffer[..size]).map_err(|error| {
                Local(format!("写入临时副本 {} 失败: {error}", target.display()))
            })?;
            copied += size as u64;
        }
        output
            .sync_data()
            .map_err(|error| Local(format!("同步临时副本 {} 失败: {error}", target.display())))?;
        Ok(copied)
    })();
    drop(output);
    if copy.is_err() {
        let _ = std::fs::remove_file(target);
    }
    copy
}

pub fn install_vanilla_with_task_names(
    app_handle: &tauri::AppHandle,
    progress_name: &str,
    version_name: &str,
    cancel_name: &str,
    mc_version: &str,
    mut ver_json: serde_json::Value,
    game_dir: &std::path::Path,
    inst_dir: &std::path::Path,
    http: &reqwest::blocking::Client,
    use_mirror: bool,
    reused_local_client: bool,
    java_arch: Option<&'static str>,
    client_ready: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<serde_json::Value, String> {
    let emit = make_emitter(app_handle, progress_name, cancel_name);
    let client_info = (|| -> Result<serde_json::Value, String> {
        if crate::instance::is_cancelled(cancel_name) {
            return Err("用户取消安装".to_string());
        }

        // 旧版 Log4j 必须使用官方修订的配置，安装时就准备好离线启动所需的文件。
        if ver_json
            .get("logging")
            .and_then(|value| value.get("client"))
            .is_some()
        {
            emit("logging", 0, 1, "下载日志安全配置...");
            ensure_client_logging_config(game_dir, &ver_json, http, use_mirror, Some(cancel_name), || {})?;
            emit("logging", 1, 1, "日志安全配置完成");
        }

        // 本地复用的 JAR 只校验，不开启网络回退。
        let client_info = required_client_download(&ver_json)?.clone();
        if reused_local_client {
            if !client_info["sha1"].as_str().is_some_and(is_valid_sha1) {
                return Err("无法确认本地客户端的官方 SHA-1".to_string());
            }
            validate_installed_client(
                &version_jar_path(inst_dir, version_name),
                &ver_json,
                Some(cancel_name),
            )?;
            emit("client", 1, 1, "已复用并校验本地版本 JAR");
        }
        Ok(client_info)
    })()
    .inspect_err(|error| {
        let _ = client_ready.send(Err(error.clone()));
    })?;
    let libraries = ver_json
        .get("libraries")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let asset_index = ver_json.get("assetIndex").cloned();

    let mut stages = VanillaStages {
        cancel_name,
        handles: Vec::new(),
    };
    let spawn_result = (|| -> Result<(), String> {
        if reused_local_client {
            let _ = client_ready.send(Ok(()));
        } else {
            stages.handles.push(spawn_vanilla_stage("version-jar", {
                let app_handle = app_handle.clone();
                let progress_name = progress_name.to_string();
                let cancel_name = cancel_name.to_string();
                let version_name = version_name.to_string();
                let inst_dir = inst_dir.to_path_buf();
                let http = http.clone();
                let client_ready = client_ready.clone();
                move || {
                    let result = download_client_stage(
                        &app_handle,
                        &progress_name,
                        &cancel_name,
                        &version_name,
                        &inst_dir,
                        &http,
                        use_mirror,
                        &client_info,
                    );
                    // 版本 JAR 发布后立即通知处理器，依赖库和资源继续并行下载。
                    let _ = client_ready.send(result.clone());
                    result
                }
            })?);
        }
        stages.handles.push(spawn_vanilla_stage("libraries", {
            let app_handle = app_handle.clone();
            let progress_name = progress_name.to_string();
            let cancel_name = cancel_name.to_string();
            let game_dir = game_dir.to_path_buf();
            let http = http.clone();
            move || {
                download_libraries_stage(
                    &app_handle,
                    &progress_name,
                    &cancel_name,
                    &game_dir,
                    &http,
                    use_mirror,
                    libraries,
                    java_arch,
                )
            }
        })?);
        if let Some(asset_index) = asset_index {
            stages.handles.push(spawn_vanilla_stage("assets", {
                let app_handle = app_handle.clone();
                let progress_name = progress_name.to_string();
                let cancel_name = cancel_name.to_string();
                let game_dir = game_dir.to_path_buf();
                let inst_dir = inst_dir.to_path_buf();
                let http = http.clone();
                move || {
                    download_assets_stage(
                        &app_handle,
                        &progress_name,
                        &cancel_name,
                        &game_dir,
                        &inst_dir,
                        &http,
                        use_mirror,
                        &asset_index,
                    )
                }
            })?);
        }
        Ok(())
    })();
    if let Err(error) = spawn_result {
        // 后续线程创建失败时，先停止并等完已启动阶段，再交给实例事务回收目录。
        let _ = crate::instance::abort_install_task(cancel_name, &error);
        let _ = client_ready.send(Err(error.clone()));
        let _ = join_vanilla_stages(cancel_name, &mut stages.handles);
        return Err(crate::instance::install_stop_error(cancel_name, error));
    }
    drop(client_ready);
    join_vanilla_stages(cancel_name, &mut stages.handles)?;

    // 合并 Loader 前记录原版依赖的默认仓库，启动修复仍可找到原来源。
    crate::instance::set_vanilla_library_maven_defaults(&mut ver_json);
    ver_json["id"] = serde_json::Value::String(version_name.to_string());
    ver_json["clientVersion"] = serde_json::Value::String(mc_version.to_string());

    if ver_json["mainClass"].is_null() {
        ver_json["mainClass"] =
            serde_json::Value::String("net.minecraft.client.main.Main".to_string());
    }
    Ok(ver_json)
}

#[derive(Debug)]
struct ClientLoggingConfig {
    id: String,
    url: Option<String>,
    sha1: String,
    size: u64,
    argument: String,
}

fn client_logging_config(json: &serde_json::Value) -> Result<Option<ClientLoggingConfig>, String> {
    let Some(client) = json.get("logging").and_then(|value| value.get("client")) else {
        return Ok(None);
    };
    let required = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("日志配置缺少 {}", key))
    };
    let file = client.get("file").ok_or("日志配置缺少 file")?;
    let id = required(file, "id")?;
    validate_logging_file_name(&id)?;
    let url = file["url"].as_str().map(str::trim).map(str::to_string);
    let sha1 = required(file, "sha1")?;
    if !is_valid_sha1(&sha1) {
        return Err("日志配置 SHA-1 无效".to_string());
    }
    let size = file
        .get("size")
        .and_then(|value| value.as_u64())
        .filter(|size| *size > 0)
        .ok_or("日志配置 size 无效")?;
    let argument = required(client, "argument")?;
    if !argument.starts_with("-D")
        || !argument.contains("${path}")
        || argument.chars().any(char::is_control)
    {
        return Err("日志配置 JVM 参数无效".to_string());
    }
    Ok(Some(ClientLoggingConfig {
        id,
        url,
        sha1,
        size,
        argument,
    }))
}

fn validate_logging_file_name(id: &str) -> Result<(), String> {
    let name = safe_path_name(id, "日志配置文件名")?;
    let device = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        device.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        device.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if name != id
        || reserved
        || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
    {
        return Err(format!("非法日志配置文件名: {}", id));
    }
    Ok(())
}

fn validate_logging_component(path: &Path, directory: bool) -> Result<(), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("检查日志配置路径失败: {}", error)),
    };
    #[cfg(windows)]
    let reparse_point = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let reparse_point = false;
    if reparse_point
        || metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err(format!(
            "日志配置路径不是普通{}: {}",
            if directory { "目录" } else { "文件" },
            path.display()
        ));
    }
    Ok(())
}

impl ClientLoggingConfig {
    fn path(&self, game_dir: &Path) -> Result<PathBuf, String> {
        let assets = resolved_assets_dir(game_dir)?;
        // 共享 assets 根目录可以解析，但日志目录、目标和断点文件都不能重定向到外部文件。
        let directory = assets.join("log_configs");
        validate_logging_component(&directory, true)?;
        let path = directory.join(&self.id);
        for managed_path in crate::downloader::fs::managed_paths(&path) {
            validate_logging_component(&managed_path, false)?;
        }
        Ok(path)
    }

    fn ensure_with(
        &self,
        game_dir: &Path,
        download: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<String, String> {
        let path = self.path(game_dir)?;
        if !crate::downloader::fs::existing_file_ok(&path, Some(self.size), Some(&self.sha1)) {
            download(&path)?;
        }
        if self.path(game_dir)? != path
            || !crate::downloader::fs::existing_file_ok(&path, Some(self.size), Some(&self.sha1))
        {
            return Err("日志安全配置校验失败，已停止启动".to_string());
        }
        // Java 使用普通 Windows 路径，避免把规范化产生的设备前缀当作配置 URI。
        let path_text = path.to_string_lossy().into_owned();
        #[cfg(windows)]
        let path_text = if let Some(unc) = path_text.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{}", unc)
        } else {
            path_text
                .strip_prefix(r"\\?\")
                .unwrap_or(&path_text)
                .to_string()
        };
        // Command 直接接收完整参数；不要按空格拆分或给路径附加字面引号。
        Ok(self.argument.replace("${path}", &path_text))
    }
}

pub(crate) fn ensure_client_logging_config(
    game_dir: &Path,
    json: &serde_json::Value,
    http: &reqwest::blocking::Client,
    use_mirror: bool,
    cancel_name: Option<&str>,
    before_download: impl FnOnce(),
) -> Result<Option<String>, String> {
    let Some(config) = client_logging_config(json)? else {
        return Ok(None);
    };
    config
        .ensure_with(game_dir, |path| {
            // 本地安全配置摘要正确时无需依赖下载地址。
            let url = config.url.as_deref().filter(|url| !url.is_empty())
                .ok_or("日志配置缺少修复下载地址")?;
            let url = super::install_artifact_url(url)
                .map_err(|error| format!("日志配置地址无效: {error}"))?;
            before_download();
            super::download_file_if_needed_cancelable(
                http,
                &url,
                path,
                Some(&config.sha1),
                Some(config.size),
                use_mirror,
                cancel_name,
            )
            .map(|_| ())
            .map_err(|error| format!("下载日志安全配置失败: {}", error))
        })
        .map(Some)
}

pub(crate) fn reuse_launch_replacement(
    destination: &Path,
    trusted_digest: bool,
    check_cancel: impl Fn() -> Result<(), String>,
    verify: impl Fn(&Path) -> Result<bool, String>,
) -> Result<bool, String> {
    use crate::downloader::{fs, manager::lock_destinations};

    let backup = fs::replacement_backup_path(destination);
    match std::fs::symlink_metadata(&backup) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("读取替换备份 {} 失败: {error}", backup.display())),
        Ok(_) => {}
    }
    let _guard = lock_destinations([destination], &check_cancel)?;
    let pending = fs::check_replacement_state(destination)?;
    if verify(destination)? {
        check_cancel()?;
        if pending && trusted_digest {
            fs::confirm_verified_replacement(destination);
        }
        return Ok(true);
    }
    if !pending || !trusted_digest || !verify(&backup)? {
        return Ok(false);
    }

    // 暂存并复验已知正确的备份，任何失败都保留原有恢复文件。
    let temporary = super::unique_temp_path(destination);
    copy_to_new_file(&backup, &temporary, &check_cancel)?;
    let result = (|| {
        if !verify(&temporary)? {
            return Err("替换备份在恢复时发生变化，已保留原文件".into());
        }
        check_cancel()?;
        fs::check_replacement_state(destination)?;
        fs::replace_file_atomically(&temporary, destination)
            .map_err(|error| format!("恢复文件 {} 失败: {error}", destination.display()))?;
        fs::confirm_verified_replacement(destination);
        Ok(true)
    })();
    if result.is_err() && fs::ensure_managed_path_safe(&temporary).is_ok() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn validate_version_metadata(
    value: serde_json::Value,
    mc_version: &str,
) -> Result<serde_json::Value, String> {
    if value["id"].as_str() != Some(mc_version) {
        return Err(format!(
            "版本元数据与所选 Minecraft {mc_version} 不匹配（id: {}）",
            value["id"]
        ));
    }
    let client = &value["downloads"]["client"];
    let has_client_url = client["url"]
        .as_str()
        .and_then(|url| reqwest::Url::parse(url).ok())
        .is_some_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some());
    if !has_client_url
        || client
            .get("sha1")
            .is_some_and(|sha1| !sha1.as_str().is_some_and(is_valid_sha1))
        || client
            .get("size")
            .is_some_and(|size| !size.as_u64().is_some_and(|size| size > 0))
    {
        return Err("版本元数据缺少有效的客户端文件信息".to_string());
    }
    super::validate_install_arguments(&value, "版本元数据")?;
    Ok(value)
}

fn fetch_vanilla_metadata_with(
    mc_version: &str,
    use_mirror: bool,
    mut fetch: impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
    is_cancelled: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    const OFFICIAL_MANIFESTS: [&str; 2] = [
        "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json",
        "https://launchermeta.mojang.com/mc/game/version_manifest_v2.json",
    ];
    let mut errors = Vec::new();
    for url in OFFICIAL_MANIFESTS {
        if is_cancelled() {
            return Err("用户取消安装".to_string());
        }
        let result = fetch(url, 8 * 1024 * 1024).and_then(|bytes| {
            let manifest = serde_json::from_slice::<serde_json::Value>(&bytes)
                .map_err(|error| format!("解析 Mojang 官方版本清单失败: {error}"))?;
            let entry = validated_manifest_entry(&manifest, mc_version)?;
            fetch_manifest_version_metadata(
                &entry,
                mc_version,
                use_mirror,
                &mut fetch,
                &is_cancelled,
            )
        });
        match result {
            Ok(json) => return Ok(json),
            Err(error) if is_cancelled() => return Err(error),
            Err(error) => errors.push(format!("{url}: {error}")),
        }
    }
    Err(format!(
        "获取 Mojang 官方版本配置失败: {}",
        errors.join(" | ")
    ))
}

fn validated_manifest_entry(
    manifest: &serde_json::Value,
    mc_version: &str,
) -> Result<serde_json::Value, String> {
    let entry = manifest["versions"]
        .as_array()
        .and_then(|versions| {
            versions
                .iter()
                .find(|item| item["id"].as_str() == Some(mc_version))
        })
        .ok_or_else(|| format!("Mojang 官方清单中没有 Minecraft {mc_version}"))?;
    let url = entry["url"]
        .as_str()
        .ok_or("Mojang 官方清单缺少版本元数据地址")?;
    super::install_artifact_url(url)?;
    if entry
        .get("sha1")
        .is_some_and(|value| !value.as_str().is_some_and(is_valid_sha1))
    {
        return Err("Mojang 官方清单的版本摘要无效".to_string());
    }
    Ok(entry.clone())
}

type VanillaStage = (&'static str, std::thread::JoinHandle<Result<(), String>>);

struct VanillaStages<'a> {
    cancel_name: &'a str,
    handles: Vec<VanillaStage>,
}

impl Drop for VanillaStages<'_> {
    fn drop(&mut self) {
        if !self.handles.is_empty() {
            // 安装提前退出时，各下载阶段必须停止写入后才能回收目录。
            let _ = crate::instance::abort_install_task(self.cancel_name, "基础游戏安装异常退出");
            for (_, handle) in self.handles.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

fn spawn_vanilla_stage(
    stage: &'static str,
    run: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<VanillaStage, String> {
    std::thread::Builder::new()
        .spawn(run)
        .map(|thread| (stage, thread))
        .map_err(|error| format!("创建 {stage} 安装线程失败: {error}"))
}

fn join_vanilla_stages(name: &str, handles: &mut Vec<VanillaStage>) -> Result<(), String> {
    let mut first_error: Option<String> = None;
    while !handles.is_empty() {
        let mut index = 0;
        let mut progressed = false;
        while index < handles.len() {
            if handles[index].1.is_finished() {
                let (stage, handle) = handles.swap_remove(index);
                progressed = true;
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        if first_error.is_none() {
                            eprintln!("[vanilla] {} 阶段失败，取消基础游戏下载: {}", stage, e);
                            let error = format!("{}: {}", stage, e);
                            let _ = crate::instance::abort_install_task(name, &error);
                            first_error = Some(error);
                        }
                    }
                    Err(_) => {
                        if first_error.is_none() {
                            eprintln!("[vanilla] {} 阶段线程异常退出，取消基础游戏下载", stage);
                            let error = format!("{} 线程异常退出", stage);
                            let _ = crate::instance::abort_install_task(name, &error);
                            first_error = Some(error);
                        }
                    }
                }
            } else {
                index += 1;
            }
        }
        if !progressed {
            if crate::instance::is_cancelled(name) && first_error.is_none() {
                first_error = Some(crate::instance::install_stop_error(
                    name,
                    "用户取消安装".to_string(),
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    }
    if let Some(error) = first_error {
        Err(crate::instance::install_stop_error(name, error))
    } else {
        Ok(())
    }
}

#[derive(Clone)]
struct VanillaDownloadTask {
    candidates: Vec<String>,
    dest: PathBuf,
    sha1: Option<String>,
    size: Option<u64>,
}

#[derive(Clone)]
struct VanillaTaskInfo {
    first_url: String,
}

fn vanilla_source_candidates(
    url: &str,
    use_mirror: bool,
    sha1: Option<&str>,
) -> Result<Vec<String>, String> {
    let official = super::install_artifact_url(url)?;
    if !sha1.is_some_and(is_valid_sha1) {
        return Ok(vec![official]);
    }
    let mirror = mirror_url(&official, true);
    let mut out = Vec::new();
    if use_mirror && mirror != official {
        out.push(mirror);
        out.push(official);
    } else {
        out.push(official);
        if mirror != out[0] {
            out.push(mirror);
        }
    }
    Ok(out)
}

fn vanilla_download_options(
    max_connections_per_file: usize,
    max_active_files: usize,
) -> DownloadEngineOptions {
    let mut options = DownloadEngineOptions::default();
    options.max_connections_per_file = max_connections_per_file.max(1);
    options.max_active_files = max_active_files.max(1);
    options.candidate_no_progress_timeout = Duration::from_secs(15);
    options.candidate_retry_delay = Duration::from_secs(15);
    options.source_cooldown_duration = Duration::from_secs(15);
    options.read_timeout = Duration::from_secs(15);
    options
}

fn build_vanilla_request(stage: &str, index: usize, task: &VanillaDownloadTask) -> DownloadRequest {
    let candidates = task
        .candidates
        .iter()
        .cloned()
        .map(DownloadCandidate::new)
        .collect::<Vec<_>>();
    let mut request = DownloadRequest::new(format!("{stage}-{index}"), candidates, &task.dest)
        .with_max_size(task.size.unwrap_or(super::MAX_INSTALL_FILE_WITHOUT_SIZE));
    if let Some(sha1) = task.sha1.as_deref().filter(|sha1| !sha1.trim().is_empty()) {
        request = request.with_expected_sha1(sha1.trim().to_string());
    }
    if let Some(size) = task.size {
        request = request.with_expected_size(size);
    }
    if super::needs_library_jar_check(&task.dest, task.sha1.as_deref()) {
        request = request.with_jar_validation();
    }
    request.require_digest_for_cache()
}

fn mark_vanilla_task_done(
    request_id: &str,
    done: &AtomicUsize,
    completed: &Mutex<HashSet<String>>,
) -> usize {
    let mut completed = completed.lock().unwrap();
    if completed.insert(request_id.to_string()) {
        done.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        done.load(Ordering::Relaxed)
    }
}

fn is_cancel_related_error(error: &str) -> bool {
    error.contains("cancelled")
        || error.contains("download cancelled")
        || error.contains("用户取消")
}

fn run_vanilla_downloads(
    app_handle: &tauri::AppHandle,
    progress_name: &str,
    cancel_name: &str,
    stage: &str,
    detail_label: &str,
    tasks: Vec<VanillaDownloadTask>,
    max_connections_per_file: usize,
    max_active_files: usize,
    report_bytes: bool,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, progress_name, cancel_name);
    let total = tasks.len();
    if total == 0 {
        emit(stage, 0, 0, detail_label);
        return Ok(());
    }

    let private_cache = (stage == "libraries")
        .then(|| app_handle.path().app_local_data_dir().ok())
        .flatten();
    let mut requests = Vec::with_capacity(tasks.len());
    let mut info_by_id = HashMap::new();
    for (index, task) in tasks.iter().enumerate() {
        let request = build_vanilla_request(stage, index, task).with_maven_cache(private_cache.as_deref());
        info_by_id.insert(
            request.id.clone(),
            VanillaTaskInfo {
                first_url: task.candidates.first().cloned().unwrap_or_default(),
            },
        );
        requests.push(request);
    }

    let options = vanilla_download_options(max_connections_per_file, max_active_files);
    let pool = install_download_pool(cancel_name, options.max_global_connections);
    let manager = DownloadManager::with_options_and_pool(options, pool)?;
    let _manager_registration = register_download_manager(cancel_name, &manager);

    let done = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(Mutex::new(HashSet::new()));
    let info_for_event = Arc::new(info_by_id.clone());
    let app_for_event = app_handle.clone();
    let name_for_event = progress_name.to_string();
    let task_id_for_event = super::progress_task_id(cancel_name);
    let stage_for_event = stage.to_string();
    let detail_for_event = detail_label.to_string();
    let done_for_event = done.clone();
    let completed_for_event = completed.clone();
    let info_for_failed_event = info_for_event.clone();
    let outcomes = manager.download_many(requests, move |event| match event {
        DownloadEvent::Progress(progress) if report_bytes => {
            let total_bytes = progress
                .total
                .unwrap_or_else(|| progress.downloaded.max(1))
                .max(progress.downloaded)
                .max(1);
            let _ = app_for_event.emit(
                "install-progress",
                serde_json::json!({
                    "name": name_for_event,
                    "task_id": task_id_for_event,
                    "stage": stage_for_event,
                    "current": progress_usize(progress.downloaded),
                    "total": progress_usize(total_bytes),
                    "detail": detail_for_event
                }),
            );
        }
        DownloadEvent::FileFinished(result) => {
            let finished =
                mark_vanilla_task_done(&result.request_id, &done_for_event, &completed_for_event);
            if !report_bytes {
                let _ = app_for_event.emit(
                    "install-progress",
                    serde_json::json!({
                        "name": name_for_event,
                        "task_id": task_id_for_event,
                        "stage": stage_for_event,
                        "current": finished,
                        "total": total,
                        "detail": format!("{} {}/{}", detail_for_event, finished, total)
                    }),
                );
            }
        }
        DownloadEvent::FileFailed {
            request_id, error, ..
        } => {
            if !is_cancel_related_error(&error) {
                let first_url = info_for_failed_event
                    .get(&request_id)
                    .map(|info| info.first_url.as_str())
                    .unwrap_or("");
                eprintln!(
                    "[vanilla] {} 文件下载失败事件: {} -> {}",
                    stage_for_event, first_url, error
                );
            }
        }
        _ => {}
    });

    let mut errors = Vec::new();
    for outcome in outcomes {
        if let DownloadOutcome::Failed {
            request_id, error, ..
        } = outcome
        {
            let first_url = info_by_id
                .get(&request_id)
                .map(|info| info.first_url.clone())
                .unwrap_or_default();
            errors.push(format!("{} -> {}", first_url, error));
        }
    }
    let was_cancelled = crate::instance::is_cancelled(cancel_name);
    if errors.is_empty() {
        if was_cancelled {
            return Err("用户取消下载".to_string());
        }
        Ok(())
    } else if was_cancelled && errors.iter().all(|error| is_cancel_related_error(error)) {
        Err("用户取消下载".to_string())
    } else {
        for error in &errors {
            eprintln!("[vanilla] {} 下载失败: {}", stage, error);
        }
        let sample = errors
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        Err(format!("{} files failed: {}", errors.len(), sample))
    }
}

fn download_client_stage(
    app_handle: &tauri::AppHandle,
    progress_name: &str,
    cancel_name: &str,
    version_name: &str,
    inst_dir: &std::path::Path,
    _http: &reqwest::blocking::Client,
    use_mirror: bool,
    client_info: &serde_json::Value,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, progress_name, cancel_name);
    emit("client", 0, 1, "下载版本 jar...");
    let client_url = client_info
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("缺少 client url")?;
    let client_sha1 = client_info.get("sha1").and_then(|v| v.as_str());
    let jar_path = version_jar_path(inst_dir, version_name);
    let task = VanillaDownloadTask {
        candidates: vanilla_source_candidates(client_url, use_mirror, client_sha1)?,
        dest: jar_path,
        sha1: client_sha1.map(str::to_string),
        size: client_info["size"].as_u64(),
    };
    run_vanilla_downloads(
        app_handle,
        progress_name,
        cancel_name,
        "client",
        "下载版本 jar...",
        vec![task],
        16,
        1,
        true,
    )
    .map_err(|e| format!("下载版本 jar 失败: {}", e))?;
    emit("client", 1, 1, "版本 jar 完成");
    Ok(())
}

fn download_libraries_stage(
    app_handle: &tauri::AppHandle,
    progress_name: &str,
    cancel_name: &str,
    game_dir: &std::path::Path,
    _http: &reqwest::blocking::Client,
    use_mirror: bool,
    libs: Vec<serde_json::Value>,
    java_arch: Option<&str>,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, progress_name, cancel_name);
    let tasks = collect_library_download_tasks(game_dir, use_mirror, &libs, java_arch)?;
    let total = tasks.len();
    emit(
        "libraries",
        0,
        total,
        &format!("下载 {} 个依赖库...", total),
    );
    run_vanilla_downloads(
        app_handle,
        progress_name,
        cancel_name,
        "libraries",
        "依赖库",
        tasks,
        1,
        32,
        false,
    )
    .map_err(|e| format!("libraries: {}", e))?;
    emit("libraries", total, total, "依赖库下载完成");
    Ok(())
}

fn collect_library_download_tasks(
    game_dir: &std::path::Path,
    use_mirror: bool,
    libs: &[serde_json::Value],
    java_arch: Option<&str>,
) -> Result<Vec<VanillaDownloadTask>, String> {
    let mut tasks = Vec::new();
    // 自动模式未确定 JVM 时按当前架构准备。切换 JVM 后由启动流程补齐对应的库。
    let java_arch = java_arch.unwrap_or(match std::env::consts::ARCH {
        "aarch64" => "arm64",
        arch => arch,
    });
    let arch_bits = if matches!(java_arch, "x86" | "arm") { "32" } else { "64" };
    for lib in libs {
        let rules = lib.get("rules");
        if !crate::instance::version_rules_allowed(rules, java_arch) {
            continue;
        }

        let lib_name = lib.get("name").and_then(|value| value.as_str());
        let base_url = lib
            .get("url")
            .and_then(|value| value.as_str())
            .unwrap_or("https://libraries.minecraft.net")
            .trim_end_matches('/');

        if let Some(artifact) = lib.get("downloads").and_then(|d| d.get("artifact")) {
            let path = artifact
                .get("path")
                .and_then(|value| value.as_str())
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .or_else(|| lib_name.map(maven_name_to_path));
            let sha1 = artifact.get("sha1").and_then(|v| v.as_str());
            if let Some(path) = path {
                let url = artifact
                    .get("url")
                    .and_then(|value| value.as_str())
                    .filter(|url| !url.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}/{}", base_url, path));
                push_library_download_task(
                    &mut tasks,
                    game_dir,
                    &path,
                    &url,
                    sha1,
                    artifact["size"].as_u64(),
                    arch_bits,
                )?;
            }
        } else if lib
            .get("natives")
            .and_then(|value| value.as_object())
            .is_none()
        {
            // 旧版元数据没有 downloads，普通库需由 Maven 坐标和可选 url 还原。
            if let Some(name) = lib_name {
                let path = maven_name_to_path(name);
                let url = format!("{}/{}", base_url, path);
                push_library_download_task(
                    &mut tasks,
                    game_dir,
                    &path,
                    &url,
                    lib["sha1"].as_str(),
                    lib["size"].as_u64(),
                    arch_bits,
                )?;
            }
        }

        if let Some(native) = native_library_for_java_arch(lib, java_arch) {
            let url = native.artifact
                .and_then(|value| value.get("url"))
                .and_then(|value| value.as_str())
                .filter(|url| !url.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}/{}", base_url, native.path));
            push_library_download_task(
                &mut tasks,
                game_dir,
                &native.path,
                &url,
                native.artifact
                    .and_then(|value| value.get("sha1"))
                    .and_then(|value| value.as_str()),
                native.artifact.and_then(|value| value["size"].as_u64()),
                arch_bits,
            )?;
        }
    }
    super::dedupe_loader_download_tasks(tasks)?.into_iter().map(|(urls, dest, sha1, size)| {
        let mut candidates = Vec::new();
        for url in urls {
            for candidate in vanilla_source_candidates(&url, use_mirror, sha1.as_deref())? {
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
        }
        Ok(VanillaDownloadTask { candidates, dest, sha1, size })
    }).collect()
}

fn push_library_download_task(
    tasks: &mut Vec<super::LoaderDownloadTask>,
    game_dir: &std::path::Path,
    path: &str,
    url: &str,
    sha1: Option<&str>,
    size: Option<u64>,
    arch_bits: &str,
) -> Result<(), String> {
    let rel_path = safe_maven_path(&path.replace("${arch}", arch_bits))?;
    tasks.push((
        url.replace("${arch}", arch_bits),
        libraries_dir(game_dir).join(rel_path),
        sha1.map(str::to_string),
        size,
    ));
    Ok(())
}

pub(crate) const MAX_ASSET_INDEX_BYTES: u64 = 64 * 1024 * 1024;

fn asset_index_download_sources(
    index: &serde_json::Value,
    index_id: &str,
    use_mirror: bool,
) -> Result<Vec<String>, String> {
    let sha1 = index["sha1"].as_str();
    let mut urls = Vec::new();
    if use_mirror && sha1.is_some_and(is_valid_sha1) && index_id != "unknown" {
        urls.push(format!(
            "https://bmclapi2.bangbang93.com/indexes/{}.json",
            urlencoding::encode(index_id),
        ));
    }
    if let Some(url) = index["url"].as_str().map(str::trim).filter(|url| !url.is_empty()) {
        match vanilla_source_candidates(url, false, sha1) {
            Ok(sources) => {
                for source in sources {
                    if !urls.contains(&source) {
                        urls.push(source);
                    }
                }
            }
            // 有可信摘要时，专用镜像可独立修复旧配置里的失效地址。
            Err(error) if urls.is_empty() => return Err(error),
            Err(_) => {}
        }
    }
    Ok(urls)
}

fn asset_index_size(index: &serde_json::Value) -> Result<Option<u64>, String> {
    let size = index["size"].as_u64();
    if size.is_some_and(|bytes| bytes > MAX_ASSET_INDEX_BYTES) {
        return Err("资源索引超过大小限制".into());
    }
    Ok(size)
}

pub(crate) fn asset_index_repair_request(
    index: &serde_json::Value,
    index_id: &str,
    path: &Path,
) -> Result<Option<DownloadRequest>, String> {
    let candidates = asset_index_download_sources(index, index_id, true)?;
    let size = asset_index_size(index)?;
    if candidates.is_empty() {
        return Ok(None);
    }
    let task = VanillaDownloadTask {
        candidates,
        dest: path.to_path_buf(),
        sha1: index["sha1"].as_str().map(str::to_string),
        size,
    };
    Ok(Some(build_vanilla_request("assetIndex", 0, &task)
        .with_max_size(size.unwrap_or(MAX_ASSET_INDEX_BYTES))))
}

fn download_assets_stage(
    app_handle: &tauri::AppHandle,
    progress_name: &str,
    cancel_name: &str,
    game_dir: &std::path::Path,
    inst_dir: &std::path::Path,
    _http: &reqwest::blocking::Client,
    use_mirror: bool,
    asset_index: &serde_json::Value,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, progress_name, cancel_name);
    let index_id = asset_index
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let index_sha1 = asset_index.get("sha1").and_then(|v| v.as_str());

    let index_id = safe_path_name(index_id, "资源索引")?;
    let assets = resolved_assets_dir(game_dir)?;
    let index_path = assets.join("indexes").join(format!("{index_id}.json"));
    emit("assetIndex", 0, 0, "下载资源索引...");
    let index_urls = asset_index_download_sources(asset_index, &index_id, use_mirror)?;
    run_vanilla_downloads(
        app_handle,
        progress_name,
        cancel_name,
        "assetIndex",
        "资源索引",
        vec![VanillaDownloadTask {
            candidates: index_urls,
            dest: index_path.clone(),
            sha1: index_sha1.map(str::to_string),
            size: asset_index_size(asset_index)?,
        }],
        1,
        1,
        false,
    )
    .map_err(|e| format!("下载资源索引失败: {}", e))?;
    emit("assetIndex", 1, 1, "资源索引完成");

    let index_content = crate::instance::read_bounded_game_json(&index_path, MAX_ASSET_INDEX_BYTES)
        .map_err(|e| format!("读取资源索引失败: {e}"))?;
    let index_json: serde_json::Value =
        serde_json::from_slice(&index_content).map_err(|e| format!("解析资源索引失败: {}", e))?;
    let (asset_tasks, _) = collect_asset_download_tasks(&assets, &index_json, use_mirror, Some(cancel_name), None)?;
    let total = asset_tasks.len();
    emit("assets", 0, total, &format!("下载 {} 个资源...", total));
    run_vanilla_downloads(
        app_handle,
        progress_name,
        cancel_name,
        "assets",
        "资源",
        asset_tasks,
        1,
        32,
        false,
    )
    .map_err(|e| format!("assets: {}", e))?;
    materialize_legacy_assets(&assets, inst_dir, &index_id, &index_json, cancel_name)?;
    emit("assets", total, total, "资源下载完成");
    Ok(())
}

const QUICK_ASSET_REPAIR_BUDGET: Duration = Duration::from_secs(5);
const QUICK_ASSET_REPAIR_FILES: usize = 24;

fn collect_asset_download_tasks(
    assets: &Path,
    index_json: &serde_json::Value,
    use_mirror: bool,
    cancel_name: Option<&str>,
    deadline: Option<Instant>,
) -> Result<(Vec<VanillaDownloadTask>, bool), String> {
    let objects = index_json["objects"]
        .as_object()
        .ok_or("资源索引缺少 objects")?;
    let objects_dir = assets.join("objects");
    let mut asset_tasks = Vec::new();
    let mut seen_hashes = HashSet::new();
    let mut seen_prefixes = HashSet::new();
    for info in objects.values() {
        if super::is_download_cancelled(cancel_name) {
            return Err("用户取消资源检查".into());
        }
        if deadline.is_some_and(|until| Instant::now() >= until) {
            return Ok((asset_tasks, true));
        }
        let hash = info.get("hash").and_then(|v| v.as_str()).unwrap_or("");
        if !is_valid_sha1(hash) {
            continue;
        }
        // 资源索引可能多个资源名指向同一个 hash，目标文件只需要下载一次。
        if !seen_hashes.insert(hash.to_string()) {
            continue;
        }
        let prefix = &hash[..2];
        let directory = objects_dir.join(prefix);
        if seen_prefixes.insert(prefix) {
            crate::downloader::fs::ensure_managed_path_safe(&directory)?;
        }
        let dest = directory.join(hash);
        let size = info["size"].as_u64();
        if deadline.is_some() {
            // 后台补齐只读取文件属性。完整修复才对已有普通资源逐项计算摘要。
            if quick_asset_file_is_present(&dest, size)? {
                continue;
            }
            if asset_tasks.len() == QUICK_ASSET_REPAIR_FILES {
                return Ok((asset_tasks, true));
            }
        }
        let url = format!(
            "https://resources.download.minecraft.net/{}/{}",
            prefix, hash
        );
        asset_tasks.push(VanillaDownloadTask {
            candidates: vanilla_source_candidates(&url, use_mirror, Some(hash))?,
            dest,
            sha1: Some(hash.to_string()),
            size,
        });
    }
    Ok((asset_tasks, false))
}

fn quick_asset_file_is_present(path: &Path, size: Option<u64>) -> Result<bool, String> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(false);
    };
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let reparse = false;
    if !metadata.is_file() || metadata.file_type().is_symlink() || reparse {
        return Err(format!("资源缓存路径不是普通文件: {}", path.display()));
    }
    Ok(size.map_or(metadata.len() > 0, |expected| metadata.len() == expected))
}

fn materialize_legacy_assets(
    assets: &Path,
    inst_dir: &Path,
    index_id: &str,
    index_json: &serde_json::Value,
    cancel_name: &str,
) -> Result<(), String> {
    materialize_virtual_assets(assets, index_id, index_json, Some(cancel_name), None, |_| {})?;
    materialize_instance_resources(assets, inst_dir, index_json, Some(cancel_name), None, |_| {})
}

pub(crate) fn repair_modern_assets_for_launch(
    assets: &Path,
    index_json: &serde_json::Value,
    cancel_name: Option<&str>,
    full_repair: bool,
    progress: impl Fn(&'static str, usize, usize) + Send + Sync + 'static,
) -> Result<Option<String>, String> {
    const INCOMPLETE: &str = "普通资源未完整校验或补齐。需要时可在实例详情执行完整修复。";
    let deadline = (!full_repair).then(|| Instant::now() + QUICK_ASSET_REPAIR_BUDGET);
    // 在读取共享盘路径之前显示检查状态，允许取消目录预检和文件校验。
    progress("assets-preflight", 0, 0);
    let (tasks, incomplete) = collect_asset_download_tasks(assets, index_json, true, cancel_name, deadline)?;
    if tasks.is_empty() {
        return Ok(incomplete.then(|| INCOMPLETE.to_owned()));
    }
    if deadline.is_some_and(|until| Instant::now() >= until) {
        return Ok(Some(INCOMPLETE.to_owned()));
    }
    let total = tasks.len();
    progress("assets-preflight", 0, total);
    let requests = tasks
        .iter()
        .enumerate()
        .map(|(index, task)| build_vanilla_request("asset-repair", index, task))
        .collect();
    let manager = match super::loader_download_manager(
        vanilla_download_options(1, if full_repair { 32 } else { 8 }), cancel_name,
    ) {
        Ok(manager) => manager,
        Err(error) if full_repair => return Err(error),
        Err(error) => return Ok(Some(format!("{INCOMPLETE} {error}"))),
    };
    let _registration = cancel_name.map(|name| register_download_manager(name, &manager));
    let watchdog = if let Some(until) = deadline {
        let (stop, wait) = std::sync::mpsc::channel::<()>();
        let optional_downloads = manager.clone();
        // 只取消普通资源的下载器。用户取消仍由整个启动任务标记决定。
        let handle = std::thread::Builder::new().name("quick-asset-repair-timeout".into()).spawn(move || {
            if wait.recv_timeout(until.saturating_duration_since(Instant::now()))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                optional_downloads.cancel_all();
            }
        });
        match handle {
            Ok(handle) => Some((stop, handle)),
            Err(error) => return Ok(Some(format!("{INCOMPLETE} {error}"))),
        }
    } else {
        None
    };
    let progress_state = Mutex::new((0usize, std::time::Instant::now()));
    let outcomes = manager.download_many(requests, move |event| {
        let Ok(mut state) = progress_state.lock() else { return };
        let (stage, current) = match event {
            DownloadEvent::FileQueued { file_index, .. } => ("assets-preflight", file_index),
            DownloadEvent::FileFinished(_) => {
                state.0 += 1;
                ("assets", state.0)
            }
            _ => return,
        };
        if current == 1 || current == total || state.1.elapsed() >= Duration::from_millis(120) {
            progress(stage, current, total);
            state.1 = std::time::Instant::now();
        }
    });
    if let Some((stop, handle)) = watchdog {
        drop(stop);
        let _ = handle.join();
    }
    if super::is_download_cancelled(cancel_name) {
        return Err("用户取消资源修复".into());
    }
    let mut failed = false;
    for outcome in outcomes {
        let DownloadOutcome::Failed { dest, error, .. } = outcome else { continue };
        if full_repair {
            return Err(format!("启动前修复游戏资源失败: {error}"));
        }
        // 下载期间若缓存位置变成了重解析点，不将路径错误当成普通下载失败。
        for path in crate::downloader::fs::managed_paths(&dest) {
            crate::downloader::fs::ensure_managed_path_safe(&path)?;
        }
        if !failed {
            eprintln!("[launch] 普通资源修复未完成: {error}");
        }
        failed = true;
    }
    Ok((incomplete || failed).then(|| INCOMPLETE.to_owned()))
}

type RepairAssetObject<'a> = dyn Fn(&Path, &str, Option<u64>) -> Result<(), String> + 'a;

fn materialize_virtual_assets(
    assets: &Path,
    index_id: &str,
    index_json: &serde_json::Value,
    cancel_name: Option<&str>,
    repair_object: Option<&RepairAssetObject<'_>>,
    mut before_item: impl FnMut(usize),
) -> Result<Option<std::path::PathBuf>, String> {
    if index_json["virtual"].as_bool() != Some(true) {
        return Ok(None);
    }
    let Some(objects) = index_json["objects"].as_object() else {
        return Ok(None);
    };
    let index_name = safe_path_name(index_id, "资源索引")?;
    let virtual_dir = assets.join("virtual");
    let root = virtual_dir.join(index_name);
    let old_root = virtual_dir.join("legacy");
    crate::downloader::fs::ensure_managed_path_safe(&root)?;
    for (index, (logical_name, info)) in objects.iter().enumerate() {
        before_item(index);
        if cancel_name.is_some_and(crate::instance::is_cancelled) {
            return Err("用户取消安装".to_string());
        }
        let Some(hash) = info["hash"].as_str().filter(|hash| is_valid_sha1(hash)) else {
            continue;
        };
        let target = crate::instance::safe_join(&root, logical_name)?;
        let source = assets.join("objects").join(&hash[..2]).join(hash);
        let relative = target
            .strip_prefix(&root)
            .map_err(|_| "虚拟资源不在当前索引目录".to_string())?;
        let old_target = old_root.join(relative);
        replace_asset_mapping(
            &source,
            &target,
            &old_target,
            hash,
            info["size"].as_u64(),
            cancel_name,
            repair_object,
        )?;
    }
    Ok(Some(root))
}

pub(crate) fn prepare_legacy_assets_for_launch(
    http: &reqwest::blocking::Client,
    game_dir: &Path,
    inst_dir: &Path,
    index_id: &str,
    index_json: &serde_json::Value,
    cancel_name: Option<&str>,
    progress: impl Fn(&'static str, usize, usize),
    before_download: impl Fn(),
) -> Result<Option<std::path::PathBuf>, String> {
    if index_json["virtual"].as_bool() != Some(true)
        && index_json["map_to_resources"].as_bool() != Some(true)
    {
        return Ok(None);
    }
    let object_count = index_json["objects"].as_object().map_or(0, |objects| objects.len());
    let mapped = if index_json["map_to_resources"].as_bool() == Some(true) {
        object_count
    } else {
        0
    };
    let virtual_count = if index_json["virtual"].as_bool() == Some(true) {
        object_count
    } else {
        0
    };
    let total = mapped.saturating_add(virtual_count);
    progress("assets", 0, total);
    if cancel_name.is_some_and(crate::instance::is_cancelled) {
        return Err("用户取消安装".to_string());
    }
    // 启动入口允许 assets 根目录被重定向，解析后仍禁止其虚拟资源子路径重定向。
    let game_assets = assets_dir(game_dir);
    let assets = resolved_assets_dir(game_dir)?;
    let index_name = safe_path_name(index_id, "资源索引")?;
    let repair_object = |source: &Path, hash: &str, size| {
        before_download();
        let url = format!(
            "https://resources.download.minecraft.net/{}/{hash}",
            &hash[..2]
        );
        super::download_file_if_needed_cancelable(http, &url, source, Some(hash), size, true, cancel_name)
            .map(|_| ())
            .map_err(|error| format!("修复旧版资源对象 {hash} 失败: {error}"))
    };
    let mut last_update = std::time::Instant::now();
    let mut report = |done| {
        if done > 0 && last_update.elapsed() >= Duration::from_millis(120) {
            progress("assets", done, total);
            last_update = std::time::Instant::now();
        }
    };
    materialize_instance_resources(
        &assets, inst_dir, index_json, cancel_name, Some(&repair_object), &mut report,
    )?;
    let virtual_assets = materialize_virtual_assets(
        &assets, &index_name, index_json, cancel_name, Some(&repair_object),
        |index| report(mapped + index),
    )?;
    progress("assets", total, total);
    // 文件操作使用规范路径，传给旧 JVM 的参数保留普通 Windows 路径。
    Ok(virtual_assets.map(|_| game_assets.join("virtual").join(index_name)))
}

fn materialize_instance_resources(
    assets: &Path,
    inst_dir: &Path,
    index_json: &serde_json::Value,
    cancel_name: Option<&str>,
    repair_object: Option<&RepairAssetObject<'_>>,
    mut before_item: impl FnMut(usize),
) -> Result<(), String> {
    use crate::downloader::fs;
    if index_json["map_to_resources"].as_bool() != Some(true) {
        return Ok(());
    }
    let Some(objects) = index_json["objects"].as_object() else {
        return Ok(());
    };
    let resources = inst_dir.join("resources");
    let cancel = cancel_name.and_then(crate::instance::install_cancel_flag).unwrap_or_default();
    let check_cancel = || check_legacy_asset_cancel(&cancel);
    for (index, (logical_name, info)) in objects.iter().enumerate() {
        before_item(index);
        check_cancel()?;
        let target = crate::instance::safe_join(&resources, logical_name)?;
        if let Ok(existing) = fs::open_stable_read(&target) {
            // 独立的实例资源允许用户改过。没有旧备份或硬链接迁移时，只读取即可。
            if !fs::check_replacement_state(&target)? && !has_multiple_hard_links(&existing, &target)? {
                continue;
            }
        }
        let mut guard = crate::downloader::manager::lock_destinations([target.as_path()], check_cancel)?;
        fs::recover_interrupted_replace(&target)?;
        if detach_existing_resource(&target, &cancel)? {
            continue;
        }

        let Some(hash) = info["hash"].as_str().filter(|hash| is_valid_sha1(hash)) else {
            continue;
        };
        let size = info["size"].as_u64();
        let source = assets.join("objects").join(&hash[..2]).join(hash);
        if !fs::existing_file_ok_with_cancel(&source, size, Some(hash), None, &cancel)? {
            let Some(repair) = repair_object else {
                return Err(format!("缺少可校验的旧版资源对象: {}", source.display()));
            };
            // 下载只锁对象路径，回来后再确认实例资源仍缺失。
            drop(guard);
            repair(&source, hash, size)?;
            guard = crate::downloader::manager::lock_destinations([target.as_path()], check_cancel)?;
            fs::recover_interrupted_replace(&target)?;
            if detach_existing_resource(&target, &cancel)? {
                continue;
            }
        }

        fs::prepare_parent(&target)?;
        let temporary = super::unique_temp_path(&target);
        let copied_size = copy_to_new_file(&source, &temporary, check_cancel)?;
        let result = (|| {
            if size.is_some_and(|size| size != copied_size)
                || !fs::existing_file_ok_with_cancel(&temporary, size, Some(hash), None, &cancel)?
            {
                return Err(format!("旧版资源对象校验失败: {}", source.display()));
            }
            check_cancel()?;
            fs::ensure_managed_path_safe(&target)?;
            match publish_file_to_vacant_name(&temporary, &target) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if detach_existing_resource(&target, &cancel)? {
                        Ok(())
                    } else {
                        Err(format!("发布旧版资源 {} 失败: {error}", target.display()))
                    }
                }
                Err(error) => Err(format!("发布旧版资源 {} 失败: {error}", target.display())),
            }
        })();
        let _ = std::fs::remove_file(&temporary);
        drop(guard);
        result?;
    }
    Ok(())
}

fn check_legacy_asset_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("用户取消安装".to_string())
    } else {
        Ok(())
    }
}

fn copy_asset_mapping(
    source: &Path,
    target: &Path,
    expected_sha1: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    use crate::downloader::fs;
    fs::prepare_parent(target)?;
    let temporary = super::unique_temp_path(target);
    let result = copy_to_new_file(source, &temporary, || check_legacy_asset_cancel(cancel))
        .and_then(|size| fs::finalize_part_file_with_cancel(
            &temporary, target, Some(size), expected_sha1, None, cancel,
        ));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn detach_existing_resource(path: &Path, cancel: &AtomicBool) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(format!("旧版资源路径已被非普通文件占用: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("检查旧版资源失败 {}: {error}", path.display())),
    }
    let file = crate::downloader::fs::open_stable_read(path)?;
    let linked = has_multiple_hard_links(&file, path)?;
    drop(file);
    if linked {
        copy_asset_mapping(path, path, None, cancel)?;
    }
    Ok(true)
}

#[cfg(windows)]
fn has_multiple_hard_links(file: &std::fs::File, path: &Path) -> Result<bool, String> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct FileInformation {
        attributes: u32,
        times: [u32; 6],
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            handle: std::os::windows::io::RawHandle,
            information: *mut FileInformation,
        ) -> i32;
    }
    let mut information = std::mem::MaybeUninit::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), information.as_mut_ptr()) } == 0 {
        return Err(format!(
            "读取旧版资源硬链接信息失败 {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(unsafe { information.assume_init() }.number_of_links > 1)
}

#[cfg(unix)]
fn has_multiple_hard_links(file: &std::fs::File, path: &Path) -> Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    file.metadata()
        .map(|metadata| metadata.nlink() > 1)
        .map_err(|error| format!("读取旧版资源硬链接信息失败 {}: {}", path.display(), error))
}

fn replace_asset_mapping(
    source: &Path,
    target: &Path,
    old_target: &Path,
    hash: &str,
    size: Option<u64>,
    cancel_name: Option<&str>,
    repair_object: Option<&RepairAssetObject<'_>>,
) -> Result<(), String> {
    use crate::downloader::fs;

    let cancel = cancel_name.and_then(crate::instance::install_cancel_flag).unwrap_or_default();
    // 已发布且摘要吻合的虚拟资源可直接从只读共享读取，不需要创建目标锁文件。
    if !fs::check_replacement_state(target)? && fs::stable_sha1_matches(target, size, hash, Some(&cancel))? {
        return Ok(());
    }
    // 旧映射只作为输入，复制后再次核对摘要；实际修复的目标才需要写锁。
    let guard = crate::downloader::manager::lock_destinations([target], || check_legacy_asset_cancel(&cancel))?;
    fs::recover_interrupted_replace(target)?;
    if fs::existing_file_ok_with_cancel(target, size, Some(hash), None, &cancel)? {
        fs::confirm_verified_replacement(target);
        return Ok(());
    }
    if !fs::existing_file_ok_with_cancel(source, size, Some(hash), None, &cancel)? {
        if old_target != target && fs::existing_file_ok_with_cancel(old_target, size, Some(hash), None, &cancel)? {
            return copy_asset_mapping(old_target, target, Some(hash), &cancel);
        }
        let Some(repair) = repair_object else {
            return Err(format!("缺少可校验的旧版虚拟资源: {}", source.display()));
        };
        // 网络修复不持有映射锁，下载器会按对象目标合并并发写入。
        drop(guard);
        repair(source, hash, size)?;
        return replace_asset_mapping(source, target, old_target, hash, size, cancel_name, None);
    }

    // 硬链接与源文件共用属性和权限，无法读写同步时应创建独立副本。
    if std::fs::OpenOptions::new().read(true).write(true).open(source).is_err() {
        return copy_asset_mapping(source, target, Some(hash), &cancel);
    }
    fs::prepare_parent(target)?;
    let temporary = super::unique_temp_path(target);
    fs::ensure_managed_path_safe(&temporary)?;
    if std::fs::hard_link(source, &temporary).is_err() {
        return copy_asset_mapping(source, target, Some(hash), &cancel);
    }
    let result = fs::finalize_part_file_with_cancel(&temporary, target, size, Some(hash), None, &cancel);
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn is_valid_sha1(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn progress_usize(value: u64) -> usize {
    value.min(usize::MAX as u64) as usize
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn 安装按已选_jvm_或当前架构下载原生库() {
        let libraries = [serde_json::json!({
            "name": "example:library:1.0",
            "natives": {"windows": "natives-windows-${arch}", "windows-arm64": "natives-arm64"},
            "downloads": {"classifiers": {
                "natives-windows-64": {"path": "example/64.jar"},
                "natives-windows-32": {"path": "example/32.jar"},
                "natives-arm64": {"path": "example/arm64.jar"},
            }}
        })];
        let root = std::path::Path::new("game");
        for (arch, expected) in [("x86", "32.jar"), ("arm64", "arm64.jar"), ("x86_64", "64.jar")] {
            let tasks = super::collect_library_download_tasks(root, false, &libraries, Some(arch))
                .unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].dest.file_name().unwrap(), expected);
        }
        let tasks = super::collect_library_download_tasks(root, false, &libraries, None).unwrap();
        let host_file = match std::env::consts::ARCH {
            "x86" => "32.jar",
            "aarch64" => "arm64.jar",
            _ => "64.jar",
        };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].dest.file_name().unwrap(), host_file);
    }
    #[test]
    fn 官方清单必须包含可用的目标版本元数据地址() {
        use serde_json::json;
        let target = "26.3";
        let stale =
            json!({"versions":[{"id":"26.2","url":"https://piston-meta.mojang.com/v.json"}]});
        let malformed = json!({"versions":[{"id":target,"url":"file:///v.json"}]});
        let valid =
            json!({"versions":[{"id":target,"url":"https://piston-meta.mojang.com/v.json"}]});
        assert!(super::validated_manifest_entry(&stale, target).is_err());
        assert!(super::validated_manifest_entry(&malformed, target).is_err());
        assert_eq!(
            super::validated_manifest_entry(&valid, target).unwrap(),
            valid["versions"][0]
        );
    }

    #[test]
    fn 首选清单版本地址不可用或校验失败后改用备用清单() {
        let metadata = serde_json::json!({
            "id": "26.3", "downloads": {"client": {"url": "https://data.invalid/client.jar"}}
        });
        let bytes = serde_json::to_vec(&metadata).unwrap();
        let sha1 = sha1_smol::Sha1::from(&bytes).digest().to_string();
        let make_manifest = |url| {
            serde_json::to_vec(&serde_json::json!({
                "versions": [{"id": "26.3", "url": url, "sha1": sha1}]
            }))
            .unwrap()
        };
        let first = "https://first.invalid/meta.json";
        let fallback = "https://fallback.invalid/meta.json";
        for broken_body in [None, Some(b"wrong digest".to_vec())] {
            let mut visited = Vec::new();
            let result = super::fetch_vanilla_metadata_with(
                "26.3",
                false,
                |url, _| {
                    visited.push(url.to_string());
                    match url {
                        url if url.starts_with("https://piston-meta.mojang.com/") => {
                            Ok(make_manifest(first))
                        }
                        url if url.starts_with("https://launchermeta.mojang.com/") => {
                            Ok(make_manifest(fallback))
                        }
                        url if url == first => {
                            broken_body.clone().ok_or_else(|| "HTTP 404".to_string())
                        }
                        url if url == fallback => Ok(bytes.clone()),
                        _ => panic!("意外的元数据地址: {url}"),
                    }
                },
                || false,
            )
            .unwrap();
            assert_eq!(result, metadata);
            assert_eq!(visited.len(), 4);
            assert_eq!(visited[1], first);
            assert_eq!(visited[3], fallback);
        }
    }

    #[test]
    fn 嵌套原版失败在兄弟任务结束前即可读取且不会被取消覆盖() {
        for stage in ["version-jar", "libraries", "assets"] {
            let name = format!("vanilla-stop-reason-{:032x}", rand::random::<u128>());
            crate::instance::try_register_cancel(&name).unwrap();
            let (observed_tx, observed_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let sibling_name = name.clone();
            let sibling = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !crate::instance::is_cancelled(&sibling_name) {
                    assert!(std::time::Instant::now() < deadline, "失败没有停止兄弟任务");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                observed_tx
                    .send(crate::instance::install_stop_reason(&sibling_name))
                    .unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                Err("用户取消下载".to_string())
            });
            let failed = std::thread::spawn(|| Err("HTTP 503".to_string()));
            let join_name = name.clone();
            let joining = std::thread::spawn(move || {
                super::join_vanilla_stages(&join_name, &mut vec![(stage, failed), ("sibling", sibling)])
            });
            let expected = format!("{stage}: HTTP 503");
            assert_eq!(
                observed_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap(),
                Some(crate::instance::InstallStopReason::Failed(expected.clone()))
            );
            assert!(!joining.is_finished());
            crate::instance::cancel_install_task(&name).unwrap();
            release_tx.send(()).unwrap();
            assert_eq!(joining.join().unwrap().unwrap_err(), expected);
            assert!(crate::instance::is_cancelled(&name));
            crate::instance::unregister_cancel(&name);
        }
    }

    #[test]
    fn 用户先取消时原版线程后续失败仍返回用户取消() {
        let name = format!("vanilla-user-stop-{:032x}", rand::random::<u128>());
        crate::instance::try_register_cancel(&name).unwrap();
        crate::instance::cancel_install_task(&name).unwrap();
        let failed = std::thread::spawn(|| Err("连接已中断".to_string()));
        assert_eq!(
            super::join_vanilla_stages(&name, &mut vec![("assets", failed)]).unwrap_err(),
            "用户取消安装"
        );
        assert_eq!(
            crate::instance::install_stop_reason(&name),
            Some(crate::instance::InstallStopReason::UserCancelled)
        );
        crate::instance::unregister_cancel(&name);
    }

    use super::{
        asset_index_repair_request, client_logging_config, collect_asset_download_tasks,
        ensure_client_logging_config, materialize_legacy_assets, replace_asset_mapping,
        reuse_launch_replacement, vanilla_download_options,
    };
    use std::path::Path;
    use std::time::{Duration, Instant};
    use crate::downloader::DownloadEngineOptions;
    use crate::instance::assets_dir;

    struct LoggingFixture(std::path::PathBuf);

    impl LoggingFixture {
        fn new() -> Self {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "oaoi_logging_test_{}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ));
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join(".fixture-owner"), b"logging-regression").unwrap();
            Self(root)
        }
    }

    #[test]
    fn 启动资源路径预检允许在启动下载器前取消() {
        let fixture = LoggingFixture::new();
        let hash = sha1_smol::Sha1::from(b"resource").digest().to_string();
        let index = serde_json::json!({"objects": {"test": {"hash": hash}}});
        let task = format!("asset-preflight-test-{}", rand::random::<u64>());
        crate::instance::try_register_cancel(&task).unwrap();
        let cancel_task = task.clone();
        let result = super::repair_modern_assets_for_launch(&fixture.0, &index, Some(&task), false,
            move |stage, current, total| {
                assert_eq!((stage, current, total), ("assets-preflight", 0, 0));
                crate::instance::cancel_install_task(&cancel_task).unwrap();
            });
        crate::instance::unregister_cancel(&task);
        assert!(result.unwrap_err().contains("取消"));
    }

    #[test]
    fn 现代资源全部提交摘要校验并按内容地址去重() {
        let fixture = LoggingFixture::new();
        let first = sha1_smol::Sha1::from(b"first").digest().to_string();
        let second = sha1_smol::Sha1::from(b"second").digest().to_string();
        let index = serde_json::json!({"objects": {
            "first": {"hash": first, "size": 5},
            "second": {"hash": second, "size": 6},
            "second-copy": {"hash": second, "size": 6}
        }});
        let first_path = fixture.0.join("objects").join(&first[..2]).join(&first);
        std::fs::create_dir_all(first_path.parent().unwrap()).unwrap();
        std::fs::write(&first_path, b"first").unwrap();
        let (tasks, incomplete) = super::collect_asset_download_tasks(&fixture.0, &index, true, None, None).unwrap();
        assert!(!incomplete);
        assert_eq!(tasks.len(), 2);
        let cached = tasks.iter().find(|task| task.dest == first_path).unwrap();
        let request = super::build_vanilla_request("asset-repair", 0, cached);
        assert_eq!(request.expected_sha1.as_deref(), Some(first.as_str()));
        assert_eq!(request.expected_size, Some(5));
        assert!(request.digest_required_for_cache);
        std::fs::write(&first_path, b"other").unwrap();
        assert!(!crate::downloader::fs::existing_file_ok(
            &request.dest,
            request.expected_size,
            request.expected_sha1.as_deref(),
        ));
    }

    impl Drop for LoggingFixture {
        fn drop(&mut self) {
            // 只清理本测试创建、带所有权标记且位于系统临时目录下的独立目录。
            let root = self.0.canonicalize().unwrap();
            assert_eq!(root, self.0);
            assert_eq!(
                root.parent(),
                Some(std::env::temp_dir().canonicalize().unwrap().as_path())
            );
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi_logging_test_"));
            assert_eq!(
                std::fs::read(root.join(".fixture-owner")).unwrap(),
                b"logging-regression"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    fn logging_metadata(content: &[u8]) -> serde_json::Value {
        serde_json::json!({"logging": {"client": {
            "argument": "-Dlog4j.configurationFile=${path}",
            "type": "log4j2-xml",
            "file": {"id": "client-1.12.xml", "size": content.len(),
                "sha1": sha1_smol::Sha1::from(content).digest().to_string(),
                "url": "https://launcher.mojang.com/test/client-1.12.xml"}
        }}})
    }

    #[test]
    fn 日志配置缺失或同长损坏时修复并按大小和哈希再次校验() {
        let fixture = LoggingFixture::new();
        let content = b"<safe/>";
        let config = client_logging_config(&logging_metadata(content))
            .unwrap()
            .unwrap();
        let path = config.path(&fixture.0).unwrap();
        assert!(!path.exists());
        for corrupt in [false, true] {
            if corrupt {
                std::fs::write(&path, b"<evil/>").unwrap();
            }
            let mut downloads = 0;
            config
                .ensure_with(&fixture.0, |dest| {
                    downloads += 1;
                    assert_eq!(dest, path);
                    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
                    std::fs::write(dest, content).unwrap();
                    Ok(())
                })
                .unwrap();
            assert_eq!(downloads, 1);
            assert_eq!(std::fs::read(&path).unwrap(), content);
        }
        config
            .ensure_with(&fixture.0, |_| panic!("正确缓存不能触发下载"))
            .unwrap();
        std::fs::write(&path, b"bad").unwrap();
        assert!(config.ensure_with(&fixture.0, |_| Ok(())).is_err());
        std::fs::write(&path, b"<evil/>").unwrap();
        assert!(config
            .ensure_with(&fixture.0, |_| Err("离线".to_string()))
            .is_err());
        let mut wrong_size = logging_metadata(content);
        wrong_size["logging"]["client"]["file"]["size"] = (content.len() + 1).into();
        let config = client_logging_config(&wrong_size).unwrap().unwrap();
        assert!(config
            .ensure_with(&fixture.0, |dest| {
                std::fs::write(dest, content).unwrap();
                Ok(())
            })
            .is_err());
    }

    #[test]
    fn 日志配置路径拒绝越界设备名和下载临时目录() {
        let fixture = LoggingFixture::new();
        for id in [
            "../victim.xml",
            r"..\victim.xml",
            "C:evil.xml",
            "a:stream",
            "CON.xml",
            "LPT¹.xml",
            "client.xml.",
            "client.xml ",
            "a|b",
            "a\0b",
            "",
        ] {
            let mut json = logging_metadata(b"<safe/>");
            json["logging"]["client"]["file"]["id"] = id.into();
            assert!(client_logging_config(&json).is_err(), "{id:?}");
        }
        let config = client_logging_config(&logging_metadata(b"<safe/>"))
            .unwrap()
            .unwrap();
        let path = config.path(&fixture.0).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let part = crate::downloader::fs::partial_path(&path);
        std::fs::create_dir(&part).unwrap();
        assert!(config
            .ensure_with(&fixture.0, |_| panic!("非法临时路径不能触发下载"))
            .is_err());
        std::fs::remove_dir(part).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(config.path(&fixture.0).is_err());
    }

    #[test]
    fn 日志配置继承且含空格中文路径保持单个参数() {
        let fixture = LoggingFixture::new();
        let game = fixture.0.join("游戏 路径");
        let content = b"<safe/>";
        for (name, json) in [
            ("parent", logging_metadata(content)),
            ("child", serde_json::json!({"inheritsFrom": "parent"})),
        ] {
            let dir = game.join("versions").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{name}.json")),
                serde_json::to_vec(&json).unwrap(),
            )
            .unwrap();
        }
        let merged = crate::instance::load_merged_version_json(&game, "child").unwrap();
        let config = client_logging_config(&merged.json).unwrap().unwrap();
        let argument = config
            .ensure_with(&game, |path| {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
                Ok(())
            })
            .unwrap();
        let argument_path = argument.strip_prefix("-Dlog4j.configurationFile=").unwrap();
        assert_eq!(
            std::path::Path::new(argument_path).canonicalize().unwrap(),
            config.path(&game).unwrap()
        );
        #[cfg(windows)]
        assert!(!argument_path.starts_with(r"\\?\"));
        assert!(argument.contains("游戏 路径"));
        assert!(!argument.contains('"'));
        let mut command = std::process::Command::new("java");
        command.arg(&argument);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![std::ffi::OsStr::new(&argument)]
        );
    }

    #[test]
    fn 无日志元数据保持兼容而不完整安全配置停止启动() {
        let fixture = LoggingFixture::new();
        let http = reqwest::blocking::Client::new();
        assert!(ensure_client_logging_config(
            &fixture.0,
            &serde_json::json!({"id":"legacy"}),
            &http,
            false,
            None,
            || panic!("没有日志元数据时不能开始下载"),
        )
        .unwrap()
        .is_none());
        for pointer in [
            "/logging/client/file/id",
            "/logging/client/file/sha1",
            "/logging/client/file/size",
            "/logging/client/argument",
        ] {
            let mut json = logging_metadata(b"<safe/>");
            *json.pointer_mut(pointer).unwrap() = serde_json::Value::Null;
            assert!(client_logging_config(&json).is_err(), "{pointer}");
        }
        let mut json = logging_metadata(b"<safe/>");
        json["logging"]["client"]["file"]["sha1"] = "invalid".into();
        assert!(client_logging_config(&json).is_err());
    }

    #[test]
    fn 完整日志配置不依赖下载地址而损坏配置仍阻止启动() {
        let fixture = LoggingFixture::new();
        let http = reqwest::blocking::Client::new();
        let bytes = b"<safe/>";
        let mut json = logging_metadata(bytes);
        let path = client_logging_config(&json).unwrap().unwrap().path(&fixture.0).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for url in [serde_json::Value::Null, serde_json::json!("invalid")] {
            json["logging"]["client"]["file"]["url"] = url;
            std::fs::write(&path, bytes).unwrap();
            assert!(ensure_client_logging_config(&fixture.0, &json, &http, false, None, || panic!("应复用本地日志配置"))
                .unwrap().is_some());
            std::fs::write(&path, b"<bad!/>").unwrap();
            assert!(ensure_client_logging_config(&fixture.0, &json, &http, false, None, || panic!("无有效 URL 时不能开始下载"))
                .unwrap_err().contains("日志配置"));
        }
    }

    #[test]
    fn 资源快速检查复用同尺寸文件且完整修复仍提交摘要校验() {
        let fixture = LoggingFixture::new();
        let hash = sha1_smol::Sha1::from(b"valid").digest().to_string();
        let index = serde_json::json!({"objects":{"example":{"hash": hash, "size": 5}}});
        let path = fixture.0.join("objects").join(&hash[..2]).join(&hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"other").unwrap();
        let (quick, incomplete) = collect_asset_download_tasks(
            &fixture.0, &index, false, None, Some(Instant::now() + Duration::from_secs(30)),
        ).unwrap();
        assert!(quick.is_empty() && !incomplete);
        let (full, incomplete) = collect_asset_download_tasks(&fixture.0, &index, false, None, None).unwrap();
        assert!(!incomplete);
        assert_eq!(full[0].sha1.as_deref(), Some(hash.as_str()));
        let index = serde_json::json!({"sha1": hash});
        let mirror = asset_index_repair_request(&index, "17", &path).unwrap().unwrap();
        assert!(mirror.candidates[0].url.ends_with("/indexes/17.json"));
        assert!(asset_index_repair_request(&serde_json::json!({}), "17", &path).unwrap().is_none());
    }

    #[test]
    fn 只有可信摘要匹配的替换备份可以恢复到目标位置() {
        let fixture = LoggingFixture::new();
        let path = fixture.0.join("index.json");
        let backup = crate::downloader::fs::replacement_backup_path(&path);
        std::fs::write(&path, b"broken").unwrap();
        std::fs::write(&backup, b"verified").unwrap();
        let digest = sha1_smol::Sha1::from(b"verified").digest().to_string();
        let verify = |path: &Path| crate::downloader::fs::stable_sha1_matches(path, Some(8), &digest, None);
        assert!(!reuse_launch_replacement(&path, false, || Ok(()), &verify).unwrap());
        assert_eq!(std::fs::read(&backup).unwrap(), b"verified");
        assert!(reuse_launch_replacement(&path, true, || Ok(()), &verify).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"verified");
        assert!(!backup.exists());
    }

    #[cfg(unix)]
    #[test]
    fn 日志配置拒绝目录文件和断点文件链接() {
        let fixture = LoggingFixture::new();
        let config = client_logging_config(&logging_metadata(b"<safe/>"))
            .unwrap()
            .unwrap();
        let path = config.path(&fixture.0).unwrap();
        let outside = fixture.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(path.parent().unwrap().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, path.parent().unwrap()).unwrap();
        assert!(config.path(&fixture.0).is_err());
        std::fs::remove_file(path.parent().unwrap()).unwrap();
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let victim = outside.join("victim.xml");
        std::fs::write(&victim, b"keep").unwrap();
        for target in crate::downloader::fs::managed_paths(&path) {
            std::os::unix::fs::symlink(&victim, &target).unwrap();
            assert!(config.path(&fixture.0).is_err());
            std::fs::remove_file(target).unwrap();
        }
        assert_eq!(std::fs::read(victim).unwrap(), b"keep");
    }

    #[test]
    fn vanilla阶段限制不会覆盖全局连接上限() {
        let options = vanilla_download_options(1, 32);
        assert_eq!(
            options.max_global_connections,
            DownloadEngineOptions::default().max_global_connections
        );
        assert_eq!(options.max_connections_per_file, 1);
        assert_eq!(options.max_active_files, 32);
    }

    #[test]
    fn 旧版资源同时映射到_virtual_和实例_resources() {
        let root = std::env::temp_dir().join(format!(
            "oaoi-legacy-assets-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let game_dir = root.join(".minecraft");
        let inst_dir = game_dir.join("versions").join("legacy-test");
        let hash = sha1_smol::Sha1::from(b"legacy asset").digest().to_string();
        let object = game_dir.join("assets/objects").join(&hash[..2]).join(&hash);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(&object, b"legacy asset").unwrap();
        let index = serde_json::json!({
            "virtual": true,
            "map_to_resources": true,
            "objects": {
                "sound/test.ogg": { "hash": hash, "size": 12 }
            }
        });

        materialize_legacy_assets(
            &assets_dir(&game_dir),
            &inst_dir,
            "legacy",
            &index,
            "unused-test-task",
        )
        .unwrap();

        assert_eq!(
            std::fs::read(game_dir.join("assets/virtual/legacy/sound/test.ogg")).unwrap(),
            b"legacy asset"
        );
        let resource = inst_dir.join("resources/sound/test.ogg");
        assert_eq!(std::fs::read(&resource).unwrap(), b"legacy asset");
        std::fs::write(&resource, b"instance resource").unwrap();
        assert_eq!(std::fs::read(&object).unwrap(), b"legacy asset");

        std::fs::remove_file(&resource).unwrap();
        std::fs::hard_link(&object, &resource).unwrap();
        let backup = crate::downloader::fs::replacement_backup_path(&resource);
        std::fs::rename(&resource, &backup).unwrap();
        super::materialize_instance_resources(
            &game_dir.join("assets"),
            &inst_dir,
            &index,
            None,
            None,
            |_| {},
        )
        .unwrap();
        assert!(!backup.exists());
        assert_eq!(std::fs::read(&resource).unwrap(), b"legacy asset");
        std::fs::write(&resource, b"detached resource").unwrap();
        assert_eq!(std::fs::read(&object).unwrap(), b"legacy asset");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn 整合包可以复用已发布的官方客户端且忽略中断安装() {
        let fixture = LoggingFixture::new();
        let game_dir = &fixture.0;
        let version = "1.20.1";
        let target = super::version_dir(game_dir, "pack");
        let target_jar = super::version_jar_path(&target, "pack");
        let canonical = super::version_dir(game_dir, version);
        let original = super::version_dir(game_dir, "existing");
        let canonical_jar = super::version_jar_path(&canonical, version);
        let original_jar = super::version_jar_path(&original, "existing");
        let body = b"launcher client bytes";
        let sha1 = sha1_smol::Sha1::from(body).digest().to_string();
        let metadata = serde_json::json!({
            "downloads": {"client": {"sha1": sha1, "size": body.len()}}
        });
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir(&canonical).unwrap();
        std::fs::write(canonical.join(".oaoi_installing"), b"pending").unwrap();
        std::fs::write(super::version_json_path(&canonical, version), b"{}").unwrap();
        std::fs::write(&canonical_jar, body).unwrap();

        let denied = super::prepare_modpack_game_client(
            game_dir,
            &target,
            "pack",
            version,
            &metadata,
            "test-reuse",
            || Err("需要正版账号".to_string()),
        );
        assert_eq!(denied.unwrap_err(), "需要正版账号");
        assert!(!target_jar.exists());

        std::fs::create_dir(&original).unwrap();
        std::fs::write(super::version_json_path(&original, "existing"), b"{}").unwrap();
        std::fs::write(&original_jar, body).unwrap();
        let reused = super::prepare_modpack_game_client(
            game_dir,
            &target,
            "pack",
            version,
            &metadata,
            "test-reuse",
            || panic!("已存在的官方游戏不需要账号验证"),
        )
        .unwrap();
        assert!(reused);
        super::validate_installed_client(&target_jar, &metadata, None).unwrap();
        std::fs::write(&target_jar, vec![0; body.len()]).unwrap();
        assert!(super::validate_installed_client(&target_jar, &metadata, None).is_err());
        assert_eq!(std::fs::read(&original_jar).unwrap(), body);
    }

    #[test]
    fn 最终客户端校验观察安装取消() {
        let fixture = LoggingFixture::new();
        let target = fixture.0.join("client.jar");
        std::fs::write(&target, b"client fixture").unwrap();
        let sha1 = sha1_smol::Sha1::from(b"client fixture").digest().to_string();
        let metadata = serde_json::json!({"downloads": {"client": {"sha1": sha1}}});
        let task = format!("verify-client-{:032x}", rand::random::<u128>());
        crate::instance::try_register_cancel(&task).unwrap();
        let before = super::validate_installed_client(&target, &metadata, Some(&task));
        crate::instance::cancel_install_task(&task).unwrap();
        let after = super::validate_installed_client(&target, &metadata, Some(&task));
        crate::instance::unregister_cancel(&task);
        before.unwrap();
        assert_eq!(after.unwrap_err(), "用户取消安装");
    }

    #[test]
    fn 客户端候选源不可读与目标复制失败保留不同结果() {
        let fixture = LoggingFixture::new();
        let source = fixture.0.join("cached.jar");
        let destination = fixture.0.join("target.tmp");
        assert!(matches!(
            super::copy_install_file(&source, &destination, || Ok(())),
            Err(super::CopyInstallFileError::Source(_))
        ));
        std::fs::write(&source, b"client").unwrap();
        std::fs::write(&destination, b"unrelated").unwrap();
        assert!(matches!(
            super::copy_install_file(&source, &destination, || Ok(())),
            Err(super::CopyInstallFileError::Local(_))
        ));
        assert_eq!(std::fs::read(destination).unwrap(), b"unrelated");
    }

    #[test]
    fn 旧版实例只补缺失资源且保留已有手动修改() {
        let fixture = LoggingFixture::new();
        let game_dir = &fixture.0;
        let assets = game_dir.join("assets");
        let instance = super::version_dir(game_dir, "test");
        let resources = instance.join("resources");
        std::fs::create_dir_all(&resources).unwrap();
        std::fs::write(resources.join("custom.ogg"), b"local customization").unwrap();
        let body = b"official object";
        let hash = sha1_smol::Sha1::from(body).digest().to_string();
        let index = serde_json::json!({
            "map_to_resources": true,
            "objects": {
                "custom.ogg": {"hash": hash, "size": body.len()},
                "sound/missing.ogg": {"hash": hash, "size": body.len()}
            },
        });
        let repair = |path: &std::path::Path, _: &str, _: Option<u64>| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
            Ok(())
        };
        super::materialize_instance_resources(&assets, &instance, &index, None, Some(&repair), |_| {})
            .unwrap();
        assert_eq!(
            std::fs::read(resources.join("sound/missing.ogg")).unwrap(),
            body
        );
        assert_eq!(
            std::fs::read(resources.join("custom.ogg")).unwrap(),
            b"local customization"
        );
    }

    #[cfg(windows)]
    #[test]
    fn 已有独立的旧版资源不等待写锁() {
        let fixture = LoggingFixture::new();
        let assets = fixture.0.join("assets");
        let instance = super::version_dir(&fixture.0, "legacy");
        let target = instance.join("resources/existing.ogg");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"custom resource").unwrap();
        let guard = crate::downloader::manager::lock_destinations([target.as_path()], || Ok(())).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let index = serde_json::json!({
                "map_to_resources": true,
                "objects": {"existing.ogg": {"hash": "0123456789abcdef0123456789abcdef01234567"}},
            });
            let result = super::materialize_instance_resources(&assets, &instance, &index, None, None, |_| {});
            tx.send(result).unwrap();
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(guard);
        worker.join().unwrap();
        result.expect("独立资源应该在释放写锁前复用").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"custom resource");
    }

    #[test]
    fn 旧版资源启动修复在显示进度后可取消() {
        let fixture = LoggingFixture::new();
        let game_dir = fixture.0.join(".minecraft");
        let instance = game_dir.join("versions/old");
        let name = format!("legacy-start-cancel-{:032x}", rand::random::<u128>());
        let _task = crate::instance::try_register_cancel(&name).unwrap();
        let progress = std::cell::Cell::new(false);
        let index = serde_json::json!({
            "virtual": true,
            "map_to_resources": true,
            "objects": { "sound/old.ogg": { "hash": "0123456789abcdef0123456789abcdef01234567" } }
        });
        let result = super::prepare_legacy_assets_for_launch(
            &reqwest::blocking::Client::new(), &game_dir, &instance, "legacy", &index,
            Some(&name), |stage, current, total| {
                assert_eq!((stage, current, total), ("assets", 0, 2));
                progress.set(true);
                crate::instance::cancel_install_task(&name).unwrap();
            },
            || panic!("取消后不能下载资源"),
        );
        crate::instance::unregister_cancel(&name);
        assert!(progress.get());
        assert_eq!(result.unwrap_err(), "用户取消安装");
        assert!(!instance.exists());
    }

    #[test]
    fn 旧虚拟资源按索引重建且仅迁移匹配的旧映射() {
        let fixture = LoggingFixture::new();
        let game_dir = fixture.0.join(".minecraft");
        let assets = game_dir.join("assets");
        let first = b"first sound";
        let second = b"second sound";
        let first_hash = sha1_smol::Sha1::from(first).digest().to_string();
        let second_hash = sha1_smol::Sha1::from(second).digest().to_string();
        let first_object = assets
            .join("objects")
            .join(&first_hash[..2])
            .join(&first_hash);
        std::fs::create_dir_all(first_object.parent().unwrap()).unwrap();
        std::fs::write(&first_object, first).unwrap();
        let old_shared = assets.join("virtual/legacy/sound/test.ogg");
        std::fs::create_dir_all(old_shared.parent().unwrap()).unwrap();
        std::fs::write(&old_shared, second).unwrap();
        let index = |hash: &str| {
            serde_json::json!({
                "virtual": true,
                "objects": {"sound/test.ogg": {"hash": hash}}
            })
        };

        let instance = game_dir.join("versions/old");
        let http = reqwest::blocking::Client::new();
        let first_path = super::prepare_legacy_assets_for_launch(
            &http,
            &game_dir,
            &instance,
            "first",
            &index(&first_hash),
            None,
            |_, _, _| {},
            || panic!("应复用本地旧版资源"),
        )
        .unwrap()
        .unwrap();
        let second_path = super::prepare_legacy_assets_for_launch(
            &http,
            &game_dir,
            &instance,
            "second",
            &index(&second_hash),
            None,
            |_, _, _| {},
            || panic!("应复用本地旧版资源"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(first_path, assets.join("virtual/first"));
        assert_eq!(second_path, assets.join("virtual/second"));
        assert_eq!(
            std::fs::read(first_path.join("sound/test.ogg")).unwrap(),
            first
        );
        assert_eq!(
            std::fs::read(second_path.join("sound/test.ogg")).unwrap(),
            second
        );
        std::fs::write(&old_shared, b"changed shared copy").unwrap();
        assert_eq!(
            std::fs::read(second_path.join("sound/test.ogg")).unwrap(),
            second
        );
        let repair = |source: &std::path::Path, hash: &str, _size: Option<u64>| {
            assert_eq!(hash, second_hash);
            crate::downloader::fs::prepare_parent(source)?;
            std::fs::write(source, second).map_err(|error| error.to_string())
        };
        let repaired = super::materialize_virtual_assets(
            &assets,
            "third",
            &index(&second_hash),
            None,
            Some(&repair),
            |_| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            std::fs::read(repaired.join("sound/test.ogg")).unwrap(),
            second
        );
    }

    #[test]
    fn 旧版资源并行安装复用共享映射且不损坏源文件() {
        let fixture = LoggingFixture::new();
        let game_dir = fixture.0.join(".minecraft");
        let content = vec![0x5a; 64 * 1024];
        let hash = sha1_smol::Sha1::from(content.as_slice())
            .digest()
            .to_string();
        let object = game_dir.join("assets/objects").join(&hash[..2]).join(&hash);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(&object, &content).unwrap();
        let index = serde_json::json!({
            "virtual": true,
            "map_to_resources": true,
            "objects": { "sound/test.ogg": { "hash": hash, "size": content.len() } }
        });
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let results = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for number in 0..8 {
                let game_dir = &game_dir;
                let index = &index;
                let barrier = barrier.clone();
                workers.push(scope.spawn(move || {
                    let instance = game_dir.join("versions").join(format!("legacy-{number}"));
                    let mut failures = Vec::new();
                    for _ in 0..12 {
                        barrier.wait();
                        if let Err(error) = materialize_legacy_assets(
                            &assets_dir(game_dir),
                            &instance,
                            "legacy",
                            index,
                            "unused-test-task",
                        ) {
                            failures.push(error);
                        }
                    }
                    failures
                }));
            }
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(results.is_empty(), "并行资源映射失败: {results:?}");
        assert_eq!(std::fs::read(&object).unwrap(), content);
        assert_eq!(
            std::fs::read(game_dir.join("assets/virtual/legacy/sound/test.ogg")).unwrap(),
            content
        );
        for number in 0..8 {
            assert_eq!(
                std::fs::read(
                    game_dir.join(format!("versions/legacy-{number}/resources/sound/test.ogg"))
                )
                .unwrap(),
                content
            );
        }
    }

    #[test]
    fn 旧版资源替换同大小错误硬链接时保留原资源() {
        let fixture = LoggingFixture::new();
        let source = fixture.0.join("new-object");
        let previous = fixture.0.join("old-object");
        let target = fixture.0.join("mapped");
        std::fs::write(&source, b"new-content").unwrap();
        std::fs::write(&previous, b"old-content").unwrap();
        std::fs::hard_link(&previous, &target).unwrap();

        let hash = sha1_smol::Sha1::from(b"new-content").digest().to_string();
        replace_asset_mapping(&source, &target, &target, &hash, None, None, None).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new-content");
        assert_eq!(std::fs::read(&source).unwrap(), b"new-content");
        assert_eq!(std::fs::read(&previous).unwrap(), b"old-content");
    }

    #[test]
    fn 旧版资源复用正确只读映射而不重新创建() {
        let fixture = LoggingFixture::new();
        let source = fixture.0.join("object");
        let target = fixture.0.join("mapped");
        std::fs::write(&source, b"same-content").unwrap();
        std::fs::copy(&source, &target).unwrap();
        let original_permissions = std::fs::metadata(&target).unwrap().permissions();
        let mut read_only = original_permissions.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&target, read_only).unwrap();

        let hash = sha1_smol::Sha1::from(b"same-content").digest().to_string();
        let result = replace_asset_mapping(&source, &target, &target, &hash, None, None, None);
        let kept_read_only = std::fs::metadata(&target).unwrap().permissions().readonly();
        // Windows 无法删除只读文件，断言前恢复本测试修改的属性，确保夹具总能清理。
        std::fs::set_permissions(&target, original_permissions).unwrap();

        result.unwrap();
        assert!(kept_read_only);
        assert_eq!(std::fs::read(&target).unwrap(), b"same-content");
        assert_eq!(std::fs::read(&source).unwrap(), b"same-content");
    }

    #[cfg(windows)]
    #[test]
    fn 只读对象可以补齐独立的旧版虚拟资源() {
        let fixture = LoggingFixture::new();
        let source = fixture.0.join("object");
        let target = fixture.0.join("mapped");
        std::fs::write(&source, b"read-only object").unwrap();
        let original = std::fs::metadata(&source).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&source, readonly).unwrap();

        let hash = sha1_smol::Sha1::from(b"read-only object").digest().to_string();
        let result = replace_asset_mapping(&source, &target, &target, &hash, None, None, None);
        let source_still_readonly = std::fs::metadata(&source).unwrap().permissions().readonly();
        std::fs::set_permissions(&source, original).unwrap();
        result.unwrap();
        assert!(source_still_readonly);
        assert_eq!(std::fs::read(&target).unwrap(), b"read-only object");
        std::fs::write(&target, b"changed mapping").unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"read-only object");
    }

    #[test]
    fn 旧版实例资源被目录占用时提示冲突且保留目录() {
        let fixture = LoggingFixture::new();
        let directory = fixture.0.join("instance");
        let resource = directory.join("resources/textures/legacy.png");
        std::fs::create_dir_all(&resource).unwrap();
        std::fs::write(resource.join("keep.txt"), b"user data").unwrap();
        let hash = sha1_smol::Sha1::from(b"resource").digest().to_string();
        let index = serde_json::json!({
            "map_to_resources": true,
            "objects": {"textures/legacy.png": {"hash": hash, "size": 8}}
        });
        let error = super::materialize_instance_resources(
            &fixture.0.join("assets"), &directory, &index, None, None, |_| {},
        ).unwrap_err();
        assert!(error.contains("非普通文件占用"), "{error}");
        assert_eq!(std::fs::read(resource.join("keep.txt")).unwrap(), b"user data");
    }
}
