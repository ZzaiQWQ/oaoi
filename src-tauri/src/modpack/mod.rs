pub mod cf_download;
pub mod download_mirror;
pub mod install;

use crate::instance::{
    resolve_game_dir, safe_path_name, try_register_cancel_for_progress, unregister_cancel,
    validate_java_classpath_path, versions_dir as minecraft_versions_dir,
};
use std::io::{Read, Seek};
use tauri::Emitter;

const INSTALL_MARKER: &str = ".oaoi_installing";
const INSTALL_COMPLETE_MARKER: &str = ".oaoi_install_complete";

fn ensure_archive_path_is_not_launcher_state(relative: &str) -> Result<(), String> {
    let first = std::path::Path::new(relative)
        .components()
        .find_map(|component| {
            if let std::path::Component::Normal(part) = component {
                Some(part)
            } else {
                None
            }
        });
    if let Some(first) = first.and_then(|part| part.to_str()) {
        // 实例根目录的启动器状态不能由整合包写入，Windows 大小写别名也一并拒绝。
        #[cfg(windows)]
        let folded = crate::instance::windows_ordinal_case_key(first);
        #[cfg(windows)]
        let first = folded.as_str();
        if first.eq_ignore_ascii_case(CF_UNCLASSIFIED_DIR) {
            return Err(format!("整合包不能覆盖下载暂存目录: {}", relative));
        }
        if first.eq_ignore_ascii_case(crate::mod_update::LEGACY_INSTANCE_DELETE_STATE_FILE) {
            return Err(format!("整合包不能覆盖启动器的实例回档状态: {}", relative));
        }
        if [INSTALL_MARKER, INSTALL_COMPLETE_MARKER]
            .iter()
            .any(|marker| marker.eq_ignore_ascii_case(first))
        {
            return Err(format!("整合包不能覆盖安装状态文件: {}", relative));
        }
    }
    Ok(())
}

pub(crate) const MAX_MODPACK_ARCHIVE_ENTRIES: usize = 50_000;
// 在线清单独立限制条目、地址和路径，ZIP 条目数无法约束它。
pub(crate) const MAX_MODPACK_MANIFEST_FILES: usize = 50_000;
pub(crate) const MAX_MODPACK_FILE_URLS: usize = 16;
pub(crate) const MAX_MODPACK_URL_LENGTH: usize = 16 * 1024;
pub(crate) const MAX_MODPACK_PATH_LENGTH: usize = 4 * 1024;
pub(crate) const MAX_MODPACK_ENTRY_SIZE: u64 = 1024 * 1024 * 1024;
pub(crate) const MAX_MODPACK_TOTAL_SIZE: u64 = 16 * 1024 * 1024 * 1024;
pub(crate) const MAX_MODPACK_MANIFEST_SIZE: u64 = 16 * 1024 * 1024;
const CF_UNCLASSIFIED_DIR: &str = ".oaoi-cf-unclassified";

pub(crate) fn validate_modpack_archive<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> Result<(), String> {
    validate_modpack_archive_with_check(archive, || Ok(()))
}

fn validate_modpack_archive_with_check<R, F>(
    archive: &mut zip::ZipArchive<R>,
    mut check_cancelled: F,
) -> Result<(), String>
where
    R: Read + Seek,
    F: FnMut() -> Result<(), String>,
{
    if archive.len() > MAX_MODPACK_ARCHIVE_ENTRIES {
        return Err(format!(
            "整合包文件数量超过限制: {} > {}",
            archive.len(),
            MAX_MODPACK_ARCHIVE_ENTRIES
        ));
    }

    let mut total_size = 0u64;
    for index in 0..archive.len() {
        check_cancelled()?;
        let entry = archive
            .by_index(index)
            .map_err(|e| format!("读取整合包条目失败: {}", e))?;
        let size = entry.size();
        if size > MAX_MODPACK_ENTRY_SIZE {
            return Err(format!(
                "整合包单个文件超过限制: {} ({} bytes)",
                entry.name(),
                size
            ));
        }
        total_size = total_size
            .checked_add(size)
            .ok_or_else(|| "整合包展开大小溢出".to_string())?;
        if total_size > MAX_MODPACK_TOTAL_SIZE {
            return Err(format!("整合包总展开大小超过限制: {} bytes", total_size));
        }
    }
    Ok(())
}

fn ensure_detection_not_cancelled(cancel_name: &str) -> Result<(), String> {
    if crate::instance::is_cancelled(cancel_name) {
        Err("用户取消安装".to_string())
    } else {
        Ok(())
    }
}

pub(crate) fn build_http_client(
    connect_timeout_secs: u64,
    timeout_secs: u64,
    pool_size: usize,
) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .pool_max_idle_per_host(pool_size)
        .connect_timeout(std::time::Duration::from_secs(connect_timeout_secs))
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| e.to_string())
}

pub fn get_required_java_major_pub(mc_version: &str) -> u32 {
    let version = mc_version.trim().to_ascii_lowercase();
    if let Some((year, week)) = parse_weekly_snapshot(&version) {
        return match (year, week) {
            (26.., _) => 25,
            (24.., _) if (year, week) >= (24, 14) => 21,
            (21.., _) if (year, week) >= (21, 19) => 17,
            (14.., _) => 8,
            _ => 7,
        };
    }

    // 愚人节版本不遵循常规版本号，不能把其前缀误当成旧版 1.x。
    if matches!(version.as_str(), "1.rv-pre1" | "3d shareware v1.34") {
        return 8;
    }
    let parts: Vec<&str> = version.split('.').collect();
    let major = parts
        .first()
        .and_then(|part| leading_number(part))
        .unwrap_or(1);
    let minor = parts
        .get(1)
        .and_then(|part| leading_number(part))
        .unwrap_or(0);
    let patch = parts
        .get(2)
        .and_then(|part| leading_number(part))
        .unwrap_or(0);
    if major >= 26 {
        return 25;
    }
    if minor >= 21 || (minor == 20 && patch >= 5) {
        return 21;
    }
    if minor >= 17 {
        return 17;
    }
    if minor < 7 || (minor == 7 && patch < 10) {
        return 7;
    }
    8
}

fn leading_number(value: &str) -> Option<u32> {
    let digits = value
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect::<String>();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

fn parse_weekly_snapshot(version: &str) -> Option<(u32, u32)> {
    let (year, remainder) = version.split_once('w')?;
    let week = leading_number(remainder)?;
    Some((year.parse().ok()?, week))
}

fn mrpack_file_required_on_client(file: &serde_json::Value, index: usize) -> Result<bool, String> {
    let Some(client) = file.get("env").and_then(|env| env.get("client")) else {
        return Ok(true);
    };
    let value = client
        .as_str()
        .ok_or_else(|| format!("Modrinth 清单第 {} 项 env.client 格式错误", index + 1))?;
    match value {
        "required" => Ok(true),
        "optional" | "unsupported" => Ok(false),
        _ => Err(format!(
            "Modrinth 清单第 {} 项包含未知的 env.client 值: {}",
            index + 1,
            value
        )),
    }
}

pub(crate) fn emit_progress(
    app: &tauri::AppHandle,
    name: &str,
    cancel_name: &str,
    stage: &str,
    current: usize,
    total: usize,
    detail: &str,
) {
    eprintln!(
        "[emit] name={}, stage={}, {}/{}",
        name, stage, current, total
    );
    let _ = app.emit(
        "install-progress",
        serde_json::json!({
            "task_id": crate::installer::progress_task_id(cancel_name),
            "name": name, "stage": stage, "current": current, "total": total, "detail": detail
        }),
    );
}

fn read_modpack_manifest(
    entry: &mut zip::read::ZipFile<'_>,
    kind: &str,
    cancel_name: &str,
) -> Result<String, String> {
    if entry.size() > MAX_MODPACK_MANIFEST_SIZE {
        return Err(format!(
            "{} 清单超过限制: {} > {} bytes",
            kind,
            entry.size(),
            MAX_MODPACK_MANIFEST_SIZE
        ));
    }
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    // 同时限制实际解压字节并分块检查取消，不能信任 ZIP 头部声明的大小。
    let mut reader = entry.take(MAX_MODPACK_MANIFEST_SIZE + 1);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        ensure_detection_not_cancelled(cancel_name)?;
        let count = reader
            .read(&mut buffer)
            .map_err(|error| format!("读取{}清单失败: {}", kind, error))?;
        if count == 0 {
            break;
        }
        if bytes.len() as u64 + count as u64 > MAX_MODPACK_MANIFEST_SIZE {
            return Err(format!(
                "{} 清单实际展开大小超过限制: {} bytes",
                kind, MAX_MODPACK_MANIFEST_SIZE
            ));
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    ensure_detection_not_cancelled(cancel_name)?;
    String::from_utf8(bytes).map_err(|error| format!("{} 清单编码无效: {}", kind, error))
}

fn open_stable_modpack_file(zip_path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 安装期间拒绝写入和替换源文件，同步软件也不能混入另一个版本。
        options.share_mode(1);
    }
    options.open(zip_path)
}

#[cfg(test)]
pub(crate) fn detect_modpack(
    zip_path: &std::path::Path,
    cancel_name: &str,
) -> Result<ModpackMeta, String> {
    let file = open_stable_modpack_file(zip_path).map_err(|e| format!("打开文件失败: {}", e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("解析zip失败: {}", e))?;
    detect_modpack_archive(&mut archive, cancel_name)
}

pub(crate) struct DownloadedModpackReader {
    file: std::fs::File,
    local_error: std::rc::Rc<std::cell::Cell<bool>>,
}

impl Read for DownloadedModpackReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.file
            .read(buffer)
            .inspect_err(|_| self.local_error.set(true))
    }
}

impl Seek for DownloadedModpackReader {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        self.file
            .seek(position)
            .inspect_err(|_| self.local_error.set(true))
    }
}

pub(crate) fn detect_downloaded_modpack(
    zip_path: &std::path::Path,
    cancel_name: &str,
) -> Result<(ModpackMeta, zip::ZipArchive<DownloadedModpackReader>), crate::installer::ArchiveCandidateError> {
    use crate::installer::ArchiveCandidateError::{Invalid, Local};

    let file = open_stable_modpack_file(zip_path)
        .map_err(|error| Local(format!("打开已下载整合包失败: {}", error)))?;
    let local_error = std::rc::Rc::new(std::cell::Cell::new(false));
    let result = (|| {
        let reader = DownloadedModpackReader {
            file,
            local_error: local_error.clone(),
        };
        let mut archive = zip::ZipArchive::new(reader)
            .map_err(|error| format!("解析已下载整合包失败: {}", error))?;
        let pack = detect_modpack_archive(&mut archive, cancel_name)?;
        install::validate_downloaded_overrides(&mut archive, &pack.kind, cancel_name)?;
        Ok((pack, archive))
    })();
    // 底层文件读取错误与 ZIP 内容损坏区分，只有后者可以丢弃候选包。
    result.map_err(|error| {
        if local_error.get() || crate::instance::is_cancelled(cancel_name) {
            Local(error)
        } else {
            Invalid(error)
        }
    })
}

fn detect_modpack_archive<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    cancel_name: &str,
) -> Result<ModpackMeta, String> {
    validate_modpack_archive_with_check(archive, || ensure_detection_not_cancelled(cancel_name))?;

    if let Ok(mut entry) = archive.by_name("modrinth.index.json") {
        let content = read_modpack_manifest(&mut entry, "Modrinth", cancel_name)?;
        let json: serde_json::Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
        let mc_version = json["dependencies"]["minecraft"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let mut loader = None;
        for (key, kind) in [
            ("fabric-loader", "fabric"),
            ("quilt-loader", "quilt"),
            ("neoforge", "neoforge"),
            ("forge", "forge"),
        ] {
            if let Some(value) = json["dependencies"].get(key) {
                let version = value.as_str().map(str::trim).unwrap_or_default();
                validate_declared_loader_version(kind, version)?;
                loader.get_or_insert((kind, version));
            }
        }
        let (loader_type, loader_version) = loader.unwrap_or(("vanilla", ""));
        if mc_version.trim().is_empty() {
            return Err("整合包清单缺少 Minecraft 版本".to_string());
        }
        let pack_name = clean_modpack_name(json["name"].as_str().unwrap_or("modpack"));
        let manifest_files = json["files"]
            .as_array()
            .ok_or_else(|| "Modrinth 清单缺少 files 数组".to_string())?;
        if manifest_files.len() > MAX_MODPACK_MANIFEST_FILES {
            return Err(format!(
                "Modrinth 清单文件数量超过限制: {} > {}",
                manifest_files.len(),
                MAX_MODPACK_MANIFEST_FILES
            ));
        }
        let mut files = Vec::with_capacity(manifest_files.len());
        for (index, manifest_file) in manifest_files.iter().enumerate() {
            ensure_detection_not_cancelled(cancel_name)?;
            // 当前导入没有可选文件选择界面，仅安装客户端必需文件。
            if !mrpack_file_required_on_client(manifest_file, index)? {
                continue;
            }
            // 合法的全角空格属于路径身份，安全校验由后续 safe_join 按原名执行。
            let path = manifest_file["path"]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("Modrinth 清单第 {} 项缺少有效 path", index + 1))?
                .to_string();
            if path.len() > MAX_MODPACK_PATH_LENGTH {
                return Err(format!("Modrinth 清单第 {} 项 path 过长", index + 1));
            }
            ensure_archive_path_is_not_launcher_state(&path)?;
            let file_size = mrpack_file_size(manifest_file, index)?;
            let download_values = manifest_file["downloads"]
                .as_array()
                .ok_or_else(|| format!("Modrinth 清单第 {} 项缺少 downloads 数组", index + 1))?;
            if download_values.len() > MAX_MODPACK_FILE_URLS {
                return Err(format!(
                    "Modrinth 清单第 {} 项下载地址过多: {} > {}",
                    index + 1,
                    download_values.len(),
                    MAX_MODPACK_FILE_URLS
                ));
            }
            let mut urls = Vec::with_capacity(download_values.len());
            for value in download_values {
                let url = value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| format!("Modrinth 清单第 {} 项包含无效下载地址", index + 1))?;
                if url.len() > MAX_MODPACK_URL_LENGTH {
                    return Err(format!("Modrinth 清单第 {} 项下载地址过长", index + 1));
                }
                urls.push(url.to_string());
            }
            if urls.is_empty() {
                return Err(format!("Modrinth 清单第 {} 项没有可用下载地址", index + 1));
            }
            let sha1 = mrpack_file_hash(manifest_file, index, "sha1", 40)?;
            let sha512 = mrpack_file_hash(manifest_file, index, "sha512", 128)?;
            files.push(MrpackFile {
                path,
                urls,
                sha1,
                sha512,
                file_size,
            });
        }
        let mr_memory = ["memory", "recommendedMemory", "recommended_memory"]
            .into_iter()
            .find_map(|key| json[key].as_u64().and_then(|value| u32::try_from(value).ok()));
        return Ok(ModpackMeta {
            kind: ModpackKind::Modrinth { files },
            mc_version,
            loader_type: loader_type.to_string(),
            loader_version: loader_version.to_string(),
            name: pack_name,
            recommended_memory_mb: mr_memory,
        });
    }

    ensure_detection_not_cancelled(cancel_name)?;
    if let Ok(mut entry) = archive.by_name("manifest.json") {
        let content = read_modpack_manifest(&mut entry, "CurseForge", cancel_name)?;
        let json: serde_json::Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
        let mc_version = json["minecraft"]["version"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let loader_info = &json["minecraft"]["modLoaders"];
        if !loader_info.is_null() && !loader_info.is_array() {
            return Err("CurseForge 清单的 modLoaders 格式错误".to_string());
        }
        let loader_type;
        let loader_version;
        if let Some(loaders) = loader_info.as_array() {
            let primary = loaders
                .iter()
                .find(|l| l["primary"].as_bool().unwrap_or(false))
                .or_else(|| loaders.first());
            if let Some(l) = primary {
                let id = l["id"].as_str().unwrap_or("");
                if id.starts_with("fabric-") {
                    loader_type = "fabric".to_string();
                    loader_version = id.trim_start_matches("fabric-").to_string();
                } else if id.starts_with("quilt-") {
                    loader_type = "quilt".to_string();
                    loader_version = id.trim_start_matches("quilt-").to_string();
                } else if id.starts_with("neoforge-") {
                    loader_type = "neoforge".to_string();
                    loader_version = id.trim_start_matches("neoforge-").to_string();
                } else if id.starts_with("forge-") {
                    loader_type = "forge".to_string();
                    loader_version = id.trim_start_matches("forge-").to_string();
                } else {
                    return Err(format!("不支持的 CurseForge Loader: {}", id));
                }
            } else {
                loader_type = "vanilla".to_string();
                loader_version = String::new();
            }
        } else {
            loader_type = "vanilla".to_string();
            loader_version = String::new();
        }
        if mc_version.trim().is_empty() {
            return Err("整合包清单缺少 Minecraft 版本".to_string());
        }
        let pack_name = clean_modpack_name(json["name"].as_str().unwrap_or("modpack"));
        validate_declared_loader_version(&loader_type, &loader_version)?;
        let loader_version = loader_version.trim().to_string();
        let override_path = json["overrides"]
            .as_str()
            .unwrap_or("overrides")
            .to_string();
        // 相同 fileID 的项目归属必须一致；重复的同一条目只安装一次。
        let mut project_by_file_id = std::collections::HashMap::new();
        let mut cf_files: Vec<CfFile> = Vec::new();
        let manifest_files = json["files"]
            .as_array()
            .ok_or_else(|| "CurseForge 清单缺少 files 数组".to_string())?;
        if manifest_files.len() > MAX_MODPACK_MANIFEST_FILES {
            return Err(format!(
                "CurseForge 清单文件数量超过限制: {} > {}",
                manifest_files.len(),
                MAX_MODPACK_MANIFEST_FILES
            ));
        }
        for (index, manifest_file) in manifest_files.iter().enumerate() {
            ensure_detection_not_cancelled(cancel_name)?;
            // 缺少 required 字段的旧清单仍按必装处理。
            if manifest_file["required"].as_bool() == Some(false) {
                continue;
            }
            let project_id = manifest_file["projectID"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(|| format!("CurseForge 清单第 {} 项缺少有效 projectID", index + 1))?;
            let file_id = manifest_file["fileID"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(|| format!("CurseForge 清单第 {} 项缺少有效 fileID", index + 1))?;
            if let Some(previous_project) = project_by_file_id.insert(file_id, project_id) {
                if previous_project != project_id {
                    return Err(format!("CurseForge 文件 {} 声明了不同的项目 ID", file_id));
                }
                eprintln!("[cf] 跳过重复 fileID: {}", file_id);
                continue;
            }
            cf_files.push(CfFile {
                project_id,
                file_id,
            });
        }
        let legacy_memory = [
            &json["memory"],
            &json["recommendedRam"],
            &json["minecraft"]["recommendedRam"],
            &json["minimumRam"],
        ]
        .into_iter()
        .filter_map(serde_json::Value::as_u64)
        .find_map(|value| {
            // 32 及以下的旧清单内存值按 GB 处理。
            let memory_mb = if value <= 32 { value * 1024 } else { value };
            u32::try_from(memory_mb).ok()
        });
        // 导出的 recommendedMemory 明确使用 MB，与原有兼容字段的单位推断独立。
        let cf_memory = legacy_memory.or_else(|| {
            json["recommendedMemory"].as_u64().and_then(|value| u32::try_from(value).ok())
        });
        return Ok(ModpackMeta {
            kind: ModpackKind::CurseForge {
                files: cf_files,
                override_path,
            },
            mc_version,
            loader_type,
            loader_version,
            name: pack_name,
            recommended_memory_mb: cf_memory,
        });
    }

    Err("未识别的整合包格式（不含 manifest.json 或 modrinth.index.json）".to_string())
}

pub(crate) fn validate_declared_loader_version(
    loader_type: &str,
    version: &str,
) -> Result<(), String> {
    match loader_type {
        "vanilla" => Ok(()),
        "fabric" | "forge" | "quilt" | "neoforge" if version.trim().is_empty() => {
            Err(format!("{} 缺少 Loader 版本", loader_type))
        }
        "fabric" | "forge" | "quilt" | "neoforge" => Ok(()),
        other => Err(format!("不支持的 Loader 类型: {}", other)),
    }
}

fn mrpack_file_hash(
    file: &serde_json::Value,
    index: usize,
    kind: &str,
    length: usize,
) -> Result<String, String> {
    file["hashes"][kind]
        .as_str()
        .filter(|hash| hash.len() == length && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("Modrinth 清单第 {} 项 {} 缺失或格式错误", index + 1, kind))
}

fn mrpack_file_size(file: &serde_json::Value, index: usize) -> Result<u64, String> {
    file.get("fileSize")
        .and_then(serde_json::Value::as_u64)
        .filter(|size| *size > 0)
        .ok_or_else(|| {
            format!(
                "Modrinth 清单第 {} 项 fileSize 缺失或格式错误，必须是大于 0 的整数（字节）",
                index + 1
            )
        })
}

pub(crate) struct MrpackFile {
    pub path: String,
    pub urls: Vec<String>,
    pub sha1: String,
    pub sha512: String,
    pub file_size: u64,
}
pub(crate) struct CfFile {
    pub project_id: u32,
    pub file_id: u32,
}

pub(crate) enum ModpackKind {
    Modrinth {
        files: Vec<MrpackFile>,
    },
    CurseForge {
        files: Vec<CfFile>,
        override_path: String,
    },
}

pub(crate) struct ModpackMeta {
    pub kind: ModpackKind,
    pub mc_version: String,
    pub loader_type: String,
    pub loader_version: String,
    pub name: String,
    pub recommended_memory_mb: Option<u32>,
}

pub(crate) fn strip_modpack_archive_suffix(name: &str) -> String {
    let mut cleaned = name.trim();
    loop {
        let lower = cleaned.to_ascii_lowercase();
        let next = if lower.ends_with(".mrpack") {
            Some(cleaned[..cleaned.len() - ".mrpack".len()].trim_end())
        } else if lower.ends_with(".zip") {
            Some(cleaned[..cleaned.len() - ".zip".len()].trim_end())
        } else {
            None
        };
        match next {
            Some(value) if !value.trim().is_empty() => cleaned = value,
            _ => break,
        }
    }
    cleaned.to_string()
}

fn clean_modpack_name(name: &str) -> String {
    let cleaned = strip_modpack_archive_suffix(name);
    if cleaned.trim().is_empty() {
        "modpack".to_string()
    } else {
        cleaned
    }
}

pub(crate) fn sanitize_name(name: &str) -> String {
    let cleaned = strip_modpack_archive_suffix(name);
    let source = if cleaned.trim().is_empty() {
        name.trim()
    } else {
        cleaned.trim()
    };
    source
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 缺少项目类型时，从 CurseForge modules 与文件名推断安装目录。
pub(crate) fn detect_target_dir(
    item: &serde_json::Value,
    fname: &str,
    inst_dir: &std::path::Path,
) -> (std::path::PathBuf, &'static str) {
    let mods_dir = inst_dir.join("mods");

    if let Some(modules) = item["modules"].as_array() {
        if !modules.is_empty() {
            let module_names: Vec<&str> =
                modules.iter().filter_map(|m| m["name"].as_str()).collect();
            if module_names.contains(&"META-INF") || module_names.contains(&"mcmod.info") {
                return (mods_dir, "mod");
            }
            if module_names.contains(&"pack.mcmeta") {
                let dir = inst_dir.join("resourcepacks");
                std::fs::create_dir_all(&dir).ok();
                return (dir, "材质包");
            }
            if module_names.contains(&"level.dat") {
                let dir = inst_dir.join("saves");
                std::fs::create_dir_all(&dir).ok();
                return (dir, "存档");
            }
        }
    }

    if fname.ends_with(".jar") {
        return (mods_dir, "mod");
    }

    let fname_lower = fname.to_lowercase();
    if fname_lower.ends_with(".zip") {
        if fname_lower.contains("shader") || fname_lower.contains("shaders") {
            let dir = inst_dir.join("shaderpacks");
            std::fs::create_dir_all(&dir).ok();
            return (dir, "光影");
        }
        if fname_lower.contains("config") || fname_lower.contains("configuration") {
            let dir = inst_dir.join("config");
            std::fs::create_dir_all(&dir).ok();
            return (dir, "配置");
        }
        let dir = inst_dir.join("resourcepacks");
        std::fs::create_dir_all(&dir).ok();
        return (dir, "材质包");
    }

    (mods_dir, "mod")
}

#[tauri::command]
pub async fn import_modpack(
    app_handle: tauri::AppHandle,
    zip_path: String,
    game_dir: String,
    java_path: String,
    java_mode: Option<String>,
    use_mirror: bool,
    display_name: Option<String>,
    progress_id: Option<String>,
    online_account_access_token: Option<String>,
    online_account_uuid: Option<String>,
) -> Result<String, String> {
    if game_dir.trim().is_empty() {
        return Err("游戏目录不能为空，请先在设置中选择 Minecraft 目录".to_string());
    }
    validate_java_classpath_path(&resolve_game_dir(&game_dir), "游戏目录")?;
    let java_mode = crate::installer::parse_java_selection_mode(java_mode.as_deref());
    let app2 = app_handle.clone();
    let progress_name = display_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            std::path::Path::new(&zip_path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("整合包")
                .to_string()
        });
    let cancel_name = crate::instance::scoped_task_key(&game_dir, &progress_name);
    let _cancel_flag = match try_register_cancel_for_progress(&cancel_name, progress_id.as_deref(), Some(&game_dir))
    {
        Ok(flag) => flag,
        Err(error) => {
            let _ = app2.emit(
                "install-progress",
                serde_json::json!({
                    "task_id": progress_id, "name": &progress_name, "stage": "error", "current": 0, "total": 0, "detail": &error
                }),
            );
            return Err(error);
        }
    };
    let progress_registration =
        crate::installer::ProgressRegistration::new(&cancel_name, progress_id);
    let launch_cancel_name = cancel_name.clone();
    std::thread::Builder::new().name("modpack-import".into()).spawn(move || {
        let _progress_registration = progress_registration;
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            do_import_modpack_named_with_cancel(
                &app_handle,
                &zip_path,
                &game_dir,
                &java_path,
                java_mode,
                use_mirror,
                Some(&progress_name),
                &cancel_name,
                move || {
                    crate::auth::ensure_game_download_allowed(
                        online_account_access_token.as_deref(),
                        online_account_uuid.as_deref(),
                    )
                },
            )
        })) {
            Ok(result) => result,
            Err(payload) => {
                Err(format!("导入线程崩溃: {}", panic_payload_to_string(payload)).into())
            }
        };
        let user_cancelled = matches!(
            crate::instance::install_stop_reason(&cancel_name),
            Some(crate::instance::InstallStopReason::UserCancelled)
        );
        unregister_cancel(&cancel_name);
        match &result {
            Ok(message) => {
                let _ = app2.emit(
                    "install-progress",
                    serde_json::json!({
                        "task_id": _progress_registration.id, "name": &progress_name, "stage": "done", "current": 1, "total": 1, "detail": message
                    }),
                );
            }
            Err(e) => {
                emit_modpack_install_failure(
                    &app2,
                    &_progress_registration.id,
                    &progress_name,
                    user_cancelled,
                    e,
                );
            }
        }
    }).map_err(|error| {
        // 启动失败时闭包会释放进度注册，取消任务仍需从表里注销。
        unregister_cancel(&launch_cancel_name);
        format!("启动整合包导入线程失败: {error}")
    })?;
    Ok("importing".to_string())
}

fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "未知错误".to_string()
    }
}

#[derive(Debug)]
pub(crate) enum ModpackInstallError {
    Install(String),
    Cleanup {
        cause: String,
        cleanup: crate::installer::UnfinishedInstanceCleanupError,
    },
}

impl From<String> for ModpackInstallError {
    fn from(error: String) -> Self {
        Self::Install(error)
    }
}

fn install_failure_stage(cancel_flag_set: bool, error: &ModpackInstallError) -> &'static str {
    // 清理错误必须进入失败详情。底层取消信息只用于分类清理成功的安装任务。
    let ModpackInstallError::Install(error) = error else {
        return "error";
    };
    let lower = error.to_ascii_lowercase();
    if cancel_flag_set
        && (error.contains("用户取消")
            || lower.contains("download cancelled")
            || lower.trim() == "cancelled"
            || error == crate::auth::GAME_DOWNLOAD_ACCOUNT_EXPIRED_MESSAGE
            || error == crate::auth::GAME_DOWNLOAD_LOGIN_REQUIRED_MESSAGE)
    {
        "cancelled"
    } else {
        "error"
    }
}

pub(crate) fn emit_modpack_install_failure(
    app: &tauri::AppHandle,
    task_id: &str,
    name: &str,
    user_cancelled: bool,
    error: &ModpackInstallError,
) {
    let stage = install_failure_stage(user_cancelled, error);
    let (detail, retained_path) = match error {
        ModpackInstallError::Install(message) => (message.clone(), None),
        ModpackInstallError::Cleanup { cause, cleanup } => (
            format!(
                "整合包安装目录清理失败：{}\n安装结果：{}",
                cleanup.detail, cause
            ),
            Some(cleanup.retained_path.to_string_lossy()),
        ),
    };
    // 只有确需补下载游戏本体时才调用下载校验。
    let kind = match (stage, detail.as_str()) {
        ("error", crate::auth::GAME_DOWNLOAD_ACCOUNT_EXPIRED_MESSAGE) => Some("game-download-account-expired"),
        ("error", crate::auth::GAME_DOWNLOAD_LOGIN_REQUIRED_MESSAGE) => Some("game-download-account-required"),
        _ => None,
    };
    eprintln!("[modpack] {stage}: {detail}");
    let _ = app.emit("install-progress", serde_json::json!({
        "task_id": task_id, "name": name, "stage": stage, "current": 0, "total": 0, "detail": detail,
        "kind": kind, "retained_path": retained_path,
    }));
}

fn remove_install_marker(marker: &std::path::Path) -> Result<(), String> {
    let mut last_error = String::new();
    for _ in 0..3 {
        match std::fs::remove_file(marker) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last_error = e.to_string();
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
        }
    }

    Err(format!("移除安装标记失败: {}", last_error))
}

fn with_new_instance_dir<T, E: From<String>>(
    game_dir: &std::path::Path,
    base_name: &str,
    cancel_name: Option<&str>,
    install: impl FnOnce(String, std::path::PathBuf) -> Result<T, E>,
) -> Result<T, E> {
    let versions_dir = minecraft_versions_dir(game_dir);
    validate_java_classpath_path(game_dir, "游戏目录")?;
    validate_java_classpath_path(&versions_dir.join(base_name), "版本目录")?;
    crate::downloader::fs::ensure_managed_path_safe(&versions_dir)?;
    std::fs::create_dir_all(&versions_dir).map_err(|e| e.to_string())?;
    crate::downloader::fs::ensure_managed_path_safe(&versions_dir)?;

    let game_dir_input = game_dir.to_str().ok_or("游戏目录无法编码为 UTF-8".to_string())?;
    for index in 0..1000 {
        if cancel_name.is_some_and(crate::instance::is_cancelled) {
            return Err("用户取消安装".to_string().into());
        }
        let name = if index == 0 {
            base_name.to_string()
        } else {
            format!("{}-{}", base_name, index)
        };
        let inst_dir = versions_dir.join(&name);
        crate::downloader::fs::ensure_managed_path_safe(&inst_dir)?;
        let lock = crate::mod_manager::mod_mutation_lock(game_dir_input, &name)?;
        let _guard = match lock.try_lock() {
            Ok(guard) => guard,
            Err(crate::transaction_lock::LockError::Busy) => continue,
            Err(crate::transaction_lock::LockError::Failed(message)) => return Err(message.into()),
        };
        let marker = crate::instance::instance_install_marker(&format!("modpack={name}"));
        match crate::instance::create_pending_instance_directory(&inst_dir, &marker, cancel_name) {
            // 持锁执行完整安装，目录发布后旧列表也不能在提交前移走它。
            Ok(()) => return install(name, inst_dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建版本目录失败: {}", e).into()),
        }
    }

    Err(format!("无法为 '{}' 找到可用版本名", base_name).into())
}

fn do_import_modpack_named_with_cancel(
    app: &tauri::AppHandle,
    zip_path: &str,
    game_dir_input: &str,
    java_path: &str,
    java_mode: crate::installer::JavaSelectionMode,
    use_mirror: bool,
    display_name: Option<&str>,
    cancel_name: &str,
    authorize_download: impl FnOnce() -> Result<(), String>,
) -> Result<String, ModpackInstallError> {
    if game_dir_input.trim().is_empty() {
        return Err("游戏目录不能为空，请先在设置中选择 Minecraft 目录".to_string().into());
    }
    let game_dir = resolve_game_dir(game_dir_input);
    validate_java_classpath_path(&game_dir, "游戏目录")?;
    let zip_file = std::path::Path::new(zip_path);
    let temp_name = display_name.unwrap_or("整合包");
    emit_progress(
        app,
        temp_name,
        cancel_name,
        "detecting",
        0,
        1,
        "正在识别整合包格式...",
    );

    let file = open_stable_modpack_file(zip_file).map_err(|error| format!("打开整合包失败: {error}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| format!("解析整合包失败: {error}"))?;
    let meta = detect_modpack_archive(&mut archive, cancel_name)?;
    install_detected_modpack(
        app,
        archive,
        game_dir_input,
        java_path,
        java_mode,
        use_mirror,
        display_name,
        cancel_name,
        meta,
        authorize_download,
    )
}

pub(crate) fn install_detected_modpack<R: Read + Seek>(
    app: &tauri::AppHandle,
    mut archive: zip::ZipArchive<R>,
    game_dir_input: &str,
    java_path: &str,
    java_mode: crate::installer::JavaSelectionMode,
    use_mirror: bool,
    display_name: Option<&str>,
    cancel_name: &str,
    meta: ModpackMeta,
    authorize_download: impl FnOnce() -> Result<(), String>,
) -> Result<String, ModpackInstallError> {
    let game_dir = resolve_game_dir(game_dir_input);
    let base_inst_name = safe_path_name(&sanitize_name(&meta.name), "版本名")?;
    with_new_instance_dir(
        &game_dir,
        &base_inst_name,
        Some(cancel_name),
        |inst_name, inst_dir| {
            let name = display_name.unwrap_or(&inst_name);
            let install_marker_path = inst_dir.join(INSTALL_MARKER);
            emit_progress(app, name, cancel_name, "detecting", 1, 1, "识别完成");

            let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                install::do_install_modpack_inner(
                    app,
                    &mut archive,
                    game_dir_input,
                    java_path,
                    java_mode,
                    use_mirror,
                    &meta,
                    &inst_dir,
                    &game_dir,
                    name,
                    cancel_name,
                    authorize_download,
                )
            })) {
                Ok(result) => result,
                Err(payload) => Err(format!(
                    "安装线程崩溃: {}",
                    panic_payload_to_string(payload)
                )),
            };
            match result {
                Err(cause) => {
                    if !matches!(inst_dir.try_exists(), Ok(false)) {
                        let marker = crate::instance::instance_install_marker(&format!("modpack={inst_name}"));
                        match crate::installer::cleanup_unfinished_instance_directory(&inst_dir, &marker) {
                            Ok(()) => eprintln!("[modpack] 安装失败，已清理: {}", inst_dir.display()),
                            Err(cleanup) => return Err(ModpackInstallError::Cleanup { cause, cleanup }),
                        }
                    }
                    Err(cause.into())
                }
                Ok(message) => {
                    // 完成标记已绑定最终 JSON，清理失败时保留已提交的实例和恢复依据。
                    remove_install_marker(&install_marker_path)
                        .map_err(|error| format!("整合包文件已保存，请在下载中心完成安装：{}", error))?;
                    Ok(message)
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{
        get_required_java_major_pub, mrpack_file_required_on_client,
        validate_modpack_archive_with_check,
    };
    use std::io::{Cursor, Write};

    #[test]
    fn 取消后清理失败仍会进入失败详情() {
        let cancelled = String::from("用户取消安装");
        assert_eq!(
            super::install_failure_stage(true, &cancelled.clone().into()),
            "cancelled"
        );
        let retained_path = std::path::PathBuf::from("launcher-data/instance-staging/retained");
        let error = super::ModpackInstallError::Cleanup {
            cause: cancelled,
            cleanup: crate::installer::UnfinishedInstanceCleanupError {
                retained_path,
                detail: "文件被占用".into(),
            },
        };
        assert_eq!(super::install_failure_stage(true, &error), "error");
    }

    #[cfg(windows)]
    #[test]
    fn windows_java分号路径在导入创建目录前被拒绝() {
        let root = std::env::temp_dir().join(format!(
            "oaoi-modpack-classpath-{}-{:032x}",
            std::process::id(),
            rand::random::<u128>()
        ));
        for (game_dir, name) in [
            (root.join("含;分号"), "正常整合包"),
            (root.clone(), "含;分号整合包"),
        ] {
            let error = super::with_new_instance_dir(&game_dir, name, None, |_, _| {
                Ok::<_, String>(())
            })
            .unwrap_err();
            assert!(error.contains("英文分号"), "{error}");
            assert!(!root.exists(), "拒绝后不应留下空版本目录");
        }
    }

    struct ManifestFixture(std::path::PathBuf);

    impl ManifestFixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "oaoi-manifest-limit-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn archive(&self, name: &str, manifest: &str, actual_size: usize) -> std::path::PathBuf {
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            writer
                .start_file(
                    name,
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated),
                )
                .unwrap();
            writer.write_all(manifest.as_bytes()).unwrap();
            writer
                .write_all(&vec![b' '; actual_size - manifest.len()])
                .unwrap();
            let mut bytes = writer.finish().unwrap().into_inner();
            let central = bytes
                .windows(4)
                .position(|part| part == b"PK\x01\x02")
                .unwrap();
            // 修改声明而不破坏压缩内容，确保超限错误来自实际读取保护。
            bytes[22..26].copy_from_slice(&4u32.to_le_bytes());
            bytes[central + 24..central + 28].copy_from_slice(&4u32.to_le_bytes());
            let path = self.0.join("sample.zip");
            std::fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for ManifestFixture {
        fn drop(&mut self) {
            let root = self.0.canonicalize().unwrap();
            assert_eq!(
                root.parent(),
                Some(std::env::temp_dir().canonicalize().unwrap().as_path())
            );
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-manifest-limit-"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 整合包归档不能覆盖实例根启动器状态() {
        for path in [
            ".oaoi_installing",
            "./.OAOI_INSTALLING/payload",
            ".oaoi_install_complete",
            crate::mod_update::LEGACY_INSTANCE_DELETE_STATE_FILE,
            "./.OAOI-DELETE-MOD-UPDATE-STATE.JSON/child",
        ] {
            assert!(
                super::ensure_archive_path_is_not_launcher_state(path).is_err(),
                "{path}"
            );
        }
        for path in [
            "config/.oaoi_installing",
            "config/.oaoi-delete-mod-update-state.json",
        ] {
            assert!(super::ensure_archive_path_is_not_launcher_state(path).is_ok());
        }
    }

    #[test]
    fn mrpack清单保留路径首尾的全角空格() {
        let fixture = ManifestFixture::new();
        let paths = ["　config/a.txt", "config/a.txt　", "mods/　library.jar"];
        let manifest = serde_json::json!({
            "name":"原始路径", "dependencies":{"minecraft":"1.21.1"},
            "files": paths.iter().map(|path| serde_json::json!({"path":path,"fileSize":1,"downloads":["https://example.invalid/a"],"hashes":{"sha1":"a".repeat(40),"sha512":"b".repeat(128)}})).collect::<Vec<_>>()
        });
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file(
                "modrinth.index.json",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        archive
            .write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        let path = fixture.0.join("paths.mrpack");
        std::fs::write(&path, archive.finish().unwrap().into_inner()).unwrap();
        let meta = super::detect_modpack(&path, "original-manifest-paths").unwrap();
        let super::ModpackKind::Modrinth { files } = meta.kind else {
            panic!("应识别为 Modrinth 包")
        };
        assert_eq!(
            files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            paths
        );
        for file in files {
            let destination = crate::instance::safe_join(&fixture.0, &file.path).unwrap();
            assert_eq!(destination, fixture.0.join(&file.path));
        }
    }

    #[test]
    fn 缺少双摘要或已声明加载器版本时报告对应字段() {
        let mut file = serde_json::json!({"hashes":{"sha1":"a".repeat(40)}});
        assert!(super::mrpack_file_hash(&file, 0, "sha512", 128)
            .unwrap_err()
            .contains("第 1 项 sha512"));
        file["hashes"]["sha512"] = serde_json::json!("b".repeat(128));
        assert!(super::mrpack_file_hash(&file, 0, "sha512", 128).is_ok());

        let fixture = ManifestFixture::new();
        for (name, manifest) in [
            (
                "modrinth.index.json",
                r#"{"dependencies":{"minecraft":"1.21.1","fabric-loader":""},"files":[]}"#,
            ),
            (
                "manifest.json",
                r#"{"minecraft":{"version":"1.21.1","modLoaders":[{"id":"fabric-","primary":true}]},"files":[]}"#,
            ),
        ] {
            let path = fixture.archive(name, manifest, manifest.len());
            let result = super::detect_modpack(&path, "empty-declared-loader");
            assert!(matches!(result, Err(error) if error.contains("fabric 缺少 Loader 版本")));
        }
    }

    #[test]
    fn 两种整合包识别均按实际清单大小拒绝伪造声明() {
        let fixture = ManifestFixture::new();
        for (name, manifest) in [
            (
                "modrinth.index.json",
                r#"{"name":"test","dependencies":{"minecraft":"1.20.1"},"files":[]}"#,
            ),
            (
                "manifest.json",
                r#"{"name":"test","minecraft":{"version":"1.20.1","modLoaders":[]},"files":[]}"#,
            ),
        ] {
            for size in [
                super::MAX_MODPACK_MANIFEST_SIZE,
                super::MAX_MODPACK_MANIFEST_SIZE + 1,
            ] {
                let path = fixture.archive(name, manifest, size as usize);
                let result = super::detect_modpack(&path, "manifest-limit-not-cancelled");
                if size <= super::MAX_MODPACK_MANIFEST_SIZE {
                    assert!(
                        result.is_ok(),
                        "边界长度的有效清单应该可识别: {:?}",
                        result.err()
                    );
                } else {
                    assert!(result.err().unwrap().contains("实际展开大小超过限制"));
                }
            }
        }
    }

    #[test]
    fn 清单读取会在解压前响应已取消任务() {
        let fixture = ManifestFixture::new();
        let path = fixture.archive("manifest.json", "{}", 256);
        let task = format!("manifest-limit-cancel-{:016x}", rand::random::<u64>());
        assert!(crate::instance::try_register_cancel(&task).is_ok());
        crate::instance::cancel_install_task(&task).unwrap();
        let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut entry = archive.by_name("manifest.json").unwrap();
        let result = super::read_modpack_manifest(&mut entry, "CurseForge", &task);
        crate::instance::unregister_cancel(&task);
        assert!(result.unwrap_err().contains("取消"));
    }

    #[test]
    fn java_version_parser_handles_suffixes_and_snapshots() {
        assert_eq!(get_required_java_major_pub("1.20.5-pre1"), 21);
        assert_eq!(get_required_java_major_pub("1.20.4"), 17);
        assert_eq!(get_required_java_major_pub("24w14a"), 21);
        assert_eq!(get_required_java_major_pub("21w19a"), 17);
        assert_eq!(get_required_java_major_pub("25w41a"), 21);
        assert_eq!(get_required_java_major_pub("25w46a"), 21);
        assert_eq!(get_required_java_major_pub("26.1-snapshot-1"), 25);
        assert_eq!(get_required_java_major_pub("1.RV-Pre1"), 8);
        assert_eq!(get_required_java_major_pub("3D Shareware v1.34"), 8);
        assert_eq!(get_required_java_major_pub("1.7.10"), 8);
        assert_eq!(get_required_java_major_pub("1.7.9"), 7);
    }

    #[test]
    fn mrpack_client_environment_imports_required_files_by_default() {
        let required = serde_json::json!({ "env": { "client": "required" } });
        let optional = serde_json::json!({ "env": { "client": "optional" } });
        let unsupported = serde_json::json!({ "env": { "client": "unsupported" } });
        let missing = serde_json::json!({});

        assert_eq!(mrpack_file_required_on_client(&required, 0), Ok(true));
        assert_eq!(mrpack_file_required_on_client(&optional, 0), Ok(false));
        assert_eq!(mrpack_file_required_on_client(&unsupported, 0), Ok(false));
        assert_eq!(mrpack_file_required_on_client(&missing, 0), Ok(true));
    }

    #[test]
    fn curseforge默认只安装必需文件并兼容缺字段的旧清单() {
        let fixture = ManifestFixture::new();
        let manifest = serde_json::json!({
            "minecraft": {"version": "1.21.1", "modLoaders": []},
            "name": "可选文件测试",
            "files": [
                {"projectID": 1, "fileID": 1, "required": false},
                {"projectID": 1, "fileID": 1, "required": true},
                {"projectID": 2, "fileID": 2},
                {"projectID": 3, "fileID": 3, "required": false}
            ]
        })
        .to_string();
        let path = fixture.0.join("optional.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        zip.start_file("manifest.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.finish().unwrap();
        let metadata = super::detect_modpack(&path, "optional-cf-fixture").unwrap();
        let super::ModpackKind::CurseForge { files, .. } = metadata.kind else {
            panic!("应识别为 CurseForge 整合包");
        };
        assert_eq!(
            files.iter().map(|file| file.file_id).collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[test]
    fn archive_validation_stops_when_cancelled() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("first.txt", options).unwrap();
        writer.write_all(b"first").unwrap();
        writer.start_file("second.txt", options).unwrap();
        writer.write_all(b"second").unwrap();
        let data = writer.finish().unwrap().into_inner();
        let mut archive = zip::ZipArchive::new(Cursor::new(data)).unwrap();
        let mut checks = 0;

        let error = validate_modpack_archive_with_check(&mut archive, || {
            checks += 1;
            if checks >= 2 {
                Err("cancelled".to_string())
            } else {
                Ok(())
            }
        })
        .unwrap_err();

        assert_eq!(error, "cancelled");
        assert_eq!(checks, 2);
    }
}
