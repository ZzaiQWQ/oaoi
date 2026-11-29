pub mod fabric;
pub mod forge;
pub mod neoforge;
mod processors;
pub mod quilt;
pub mod vanilla;


const MAX_INSTALLER_ARCHIVE_ENTRIES: usize = 10_000;
const MAX_INSTALLER_ENTRY_SIZE: u64 = 512 * 1024 * 1024;
const MAX_INSTALLER_TOTAL_SIZE: u64 = 2 * 1024 * 1024 * 1024;

struct MavenCoordinate<'a> {
    group: &'a str,
    artifact: &'a str,
    version: &'a str,
    classifier: Option<&'a str>,
    extension: &'a str,
}

fn parse_maven_coordinate(name: &str) -> Option<MavenCoordinate<'_>> {
    let mut parts = name.split(':');
    let group = parts.next()?;
    let artifact = parts.next()?;
    let version = parts.next()?;
    let classifier = parts.next();
    // 兼容版本字段和分类器字段中的扩展名，沿用版本字段优先的规则。
    let (version, classifier, extension) = if let Some((version, extension)) =
        version.split_once('@')
    {
        (version, classifier, extension)
    } else if let Some((classifier, extension)) = classifier.and_then(|value| value.split_once('@')) {
        (version, Some(classifier), extension)
    } else {
        (version, classifier, "jar")
    };
    Some(MavenCoordinate {
        group,
        artifact,
        version,
        classifier,
        extension,
    })
}

/// 将 Maven 坐标转换为仓库内的相对文件路径。
pub fn maven_name_to_path(name: &str) -> String {
    let Some(MavenCoordinate {
        group,
        artifact,
        version,
        classifier,
        extension,
    }) = parse_maven_coordinate(name) else {
        return name.to_string();
    };
    let group = group.replace('.', "/");
    if let Some(classifier) = classifier {
        format!("{group}/{artifact}/{version}/{artifact}-{version}-{classifier}.{extension}")
    } else {
        format!("{group}/{artifact}/{version}/{artifact}-{version}.{extension}")
    }
}

pub fn maven_name_to_path_with_classifier(name: &str, classifier: &str) -> String {
    if name.split(':').count() >= 4 {
        return maven_name_to_path(name);
    }
    maven_name_to_path(&format!("{}:{}", name, classifier))
}

pub(crate) struct NativeLibrary<'a> {
    pub(crate) path: String,
    pub(crate) artifact: Option<&'a serde_json::Value>,
}

pub(crate) fn native_library_for_java_arch<'a>(
    lib: &'a serde_json::Value,
    java_arch: &str,
) -> Option<NativeLibrary<'a>> {
    if !crate::instance::version_rules_allowed(lib.get("rules"), java_arch) {
        return None;
    }
    let natives = lib.get("natives")?;
    let arm64 = matches!(java_arch, "arm64" | "aarch64");
    let raw_classifier = match arm64 {
        true => natives.get("windows-arm64").and_then(|value| value.as_str()),
        false => None,
    }
    .or_else(|| natives.get("windows").and_then(|value| value.as_str()))?;
    let bits = if matches!(java_arch, "x86" | "arm") { "32" } else { "64" };
    let classifier = raw_classifier.replace("${arch}", bits);
    let classifiers = lib.get("downloads").and_then(|data| data.get("classifiers"));
    let artifact = classifiers.and_then(|entries| {
        entries.get(&classifier).or_else(|| entries.get(raw_classifier))
    });
    let path = artifact
        .and_then(|entry| entry.get("path"))
        .and_then(|entry| entry.as_str())
        .filter(|path| !path.is_empty())
        .map(|path| path.replace("${arch}", bits))
        .or_else(|| {
            lib.get("name")
                .and_then(|name| name.as_str())
                .map(|name| maven_name_to_path_with_classifier(name, &classifier))
        })?;
    Some(NativeLibrary {
        path,
        artifact,
    })
}

pub fn default_library_maven_base(lib_name: &str, is_native: bool) -> &'static str {
    if is_native || !lib_name.starts_with("net.minecraftforge:") {
        "https://libraries.minecraft.net"
    } else {
        "https://maven.minecraftforge.net"
    }
}

pub(crate) fn library_maven_base_for_loader(
    lib_name: &str,
    loader: &str,
    is_native: bool,
) -> &'static str {
    match (loader, is_native) {
        ("fabric", false) => "https://maven.fabricmc.net",
        ("quilt", false) => "https://maven.quiltmc.org/repository/release",
        ("neoforge", false) => "https://maven.neoforged.net/releases",
        _ => default_library_maven_base(lib_name, is_native),
    }
}

pub fn installer_generated_client_library(lib_name: &str) -> bool {
    let parts: Vec<&str> = lib_name.split(':').collect();
    if parts.len() < 4 {
        return false;
    }
    let classifier = parts[3].split('@').next().unwrap_or(parts[3]);
    if classifier != "client" {
        return false;
    }
    // 新版 Forge/NeoForge 的 client 库由 installer processor 生成，没有远端下载地址。
    matches!(
        (parts[0], parts[1]),
        ("net.minecraftforge", "forge")
            | ("net.neoforged", "forge")
            | ("net.neoforged", "neoforge")
    )
}

pub fn safe_maven_path(path: &str) -> Result<std::path::PathBuf, String> {
    let normalized = path.replace('\\', "/");
    let mut out = std::path::PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("非法 Maven 路径: {}", path));
        }
        let valid = part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'));
        if !valid {
            return Err(format!("非法 Maven 路径: {}", path));
        }
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        return Err("Maven 路径不能为空".to_string());
    }
    Ok(out)
}

fn profile_literal(value: &str) -> Option<&str> {
    // 成对单引号表示 profile 字面量，去引号后不能再解释为 Maven 或归档路径。
    value.strip_prefix('\'')?.strip_suffix('\'')
}

pub fn build_data_map(
    profile: &serde_json::Value,
    libs_dir: &std::path::Path,
    client_jar: &std::path::Path,
    installer_path: &std::path::Path,
    temp_dir: &std::path::Path,
    mc_version: &str,
) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    map.insert("SIDE".to_string(), "client".to_string());
    map.insert(
        "ROOT".to_string(),
        libs_dir
            .parent()
            .unwrap_or(libs_dir)
            .to_string_lossy()
            .to_string(),
    );
    map.insert(
        "MINECRAFT_JAR".to_string(),
        client_jar.to_string_lossy().to_string(),
    );
    map.insert("MINECRAFT_VERSION".to_string(), mc_version.to_string());
    map.insert(
        "INSTALLER".to_string(),
        installer_path.to_string_lossy().to_string(),
    );
    map.insert(
        "LIBRARY_DIR".to_string(),
        libs_dir.to_string_lossy().to_string(),
    );
    if let Some(data) = profile["data"].as_object() {
        for (key, val) in data {
            let v = val["client"].as_str().unwrap_or(val.as_str().unwrap_or(""));
            if let Some(literal) = profile_literal(v) {
                map.insert(key.clone(), literal.to_string());
            } else if v.starts_with('[') && v.ends_with(']') {
                let coord = &v[1..v.len() - 1];
                let path = maven_name_to_path(coord);
                if let Ok(path) = safe_maven_path(&path) {
                    map.insert(
                        key.clone(),
                        libs_dir.join(path).to_string_lossy().to_string(),
                    );
                }
            } else if v.starts_with('/') {
                if let Ok(real_path) = safe_join(temp_dir, &v[1..]) {
                    map.insert(key.clone(), real_path.to_string_lossy().to_string());
                }
            } else {
                map.insert(key.clone(), v.to_string());
            }
        }
    }
    map
}

/// 解析 processor 参数中的字面量、{DATA} 和 [maven] 引用
pub fn resolve_data_arg(
    s: &str,
    data_map: &std::collections::HashMap<String, String>,
    libs_dir: &std::path::Path,
) -> String {
    if let Some(literal) = profile_literal(s) {
        literal.to_string()
    } else if s.starts_with('{') && s.ends_with('}') {
        let key = &s[1..s.len() - 1];
        data_map.get(key).cloned().unwrap_or_else(|| s.to_string())
    } else if s.starts_with('[') && s.ends_with(']') {
        let coord = &s[1..s.len() - 1];
        let path = maven_name_to_path(coord);
        safe_maven_path(&path)
            .map(|path| libs_dir.join(path).to_string_lossy().to_string())
            .unwrap_or_else(|_| s.to_string())
    } else {
        s.to_string()
    }
}

/// 区分可切换来源的归档错误、本地终止和可延期重试的网络错误。
#[derive(Debug)]
pub(crate) enum ArchiveCandidateError {
    Invalid(String),
    Local(String),
    Deferred(crate::downloader::manager::DeferredDownload),
}

pub(crate) fn archive_download_error(
    error: crate::downloader::manager::DownloadOneError,
) -> ArchiveCandidateError {
    use crate::downloader::manager::DownloadOneError;

    let error = match error {
        DownloadOneError::Failed(error) => error,
        DownloadOneError::Deferred(deferred) => return ArchiveCandidateError::Deferred(deferred),
    };
    if crate::downloader::file_task::is_local_terminal_error(&error)
        || error == "cancelled"
        || error.contains("unsafe managed path")
    {
        ArchiveCandidateError::Local(error)
    } else {
        ArchiveCandidateError::Invalid(error)
    }
}

pub(crate) fn try_archive_candidates<T>(
    candidates: Vec<DownloadCandidate>,
    cancel_name: Option<&str>,
    try_candidate: impl FnMut(DownloadCandidate, Option<Box<DownloadRequest>>, bool) -> Result<T, ArchiveCandidateError>,
) -> Result<T, String> {
    try_archive_candidates_with_wait(candidates, cancel_name, || {}, try_candidate)
}

pub(crate) fn try_archive_candidates_with_wait<T>(
    candidates: Vec<DownloadCandidate>,
    cancel_name: Option<&str>,
    on_wait: impl Fn(),
    mut try_candidate: impl FnMut(DownloadCandidate, Option<Box<DownloadRequest>>, bool) -> Result<T, ArchiveCandidateError>,
) -> Result<T, String> {
    use std::time::{Duration, Instant};

    let mut errors = Vec::new();
    let now = Instant::now();
    let mut attempts: Vec<_> = candidates.into_iter()
        .map(|candidate| (now, candidate, None, String::new()))
        .collect();
    let mut last_progress = None::<Instant>;
    let mut remaining_source_wait = crate::downloader::options::MAX_SOURCE_WAIT_PER_TASK;
    while let Some((index, (ready, _, _, reason))) = attempts.iter().enumerate()
        .min_by_key(|(_, (ready, _, _, _))| *ready)
    {
        if is_download_cancelled(cancel_name) {
            return Err("用户取消下载".to_string());
        }
        // 保留下载器的实际重试预算，暂时退出以释放外层文件锁。
        let waiting = ready.saturating_duration_since(Instant::now());
        if !waiting.is_zero() {
            if waiting > remaining_source_wait {
                return Err(crate::downloader::manager::source_wait_budget_error(reason));
            }
            if last_progress.is_none_or(|time| time.elapsed() >= Duration::from_secs(15)) {
                on_wait();
                last_progress = Some(Instant::now());
            }
            let start = Instant::now();
            std::thread::sleep(waiting.min(Duration::from_millis(250)));
            remaining_source_wait = remaining_source_wait.saturating_sub(start.elapsed());
            continue;
        }
        let (_, candidate, retry, _) = attempts.remove(index);
        let source = candidate.label.clone().unwrap_or_else(|| candidate.url.clone());
        let result = try_candidate(candidate.clone(), retry, !attempts.is_empty());
        if is_download_cancelled(cancel_name) {
            return Err("用户取消下载".to_string());
        }
        match result {
            Ok(value) => return Ok(value),
            Err(ArchiveCandidateError::Local(error)) => return Err(error),
            Err(ArchiveCandidateError::Deferred(deferred)) => {
                if let Some(ready) = Instant::now().checked_add(deferred.wait) {
                    eprintln!("[install] {source} 暂不可用，等待来源恢复: {}", deferred.reason);
                    attempts.push((ready, candidate, Some(deferred.request), deferred.reason));
                } else {
                    errors.push(format!("{source}: {}", deferred.reason));
                }
            }
            Err(ArchiveCandidateError::Invalid(error)) => {
                eprintln!("[install] {source} 的安装归档不可用: {error}");
                errors.push(format!("{source}: {error}"));
            }
        }
    }
    Err(format!("所有安装归档来源均不可用: {}", errors.join(" | ")))
}

#[derive(Default)]
pub(crate) struct ArchivePaths {
    entries: std::collections::HashMap<(usize, String), (usize, bool)>,
}

impl ArchivePaths {
    pub(crate) fn destination(
        &mut self,
        root: &std::path::Path,
        relative: &str,
        directory: bool,
    ) -> Result<std::path::PathBuf, ArchiveCandidateError> {
        use std::collections::hash_map::Entry;

        let path = safe_join(root, relative).map_err(ArchiveCandidateError::Invalid)?;
        let relative_path = path
            .strip_prefix(root)
            .map_err(|_| ArchiveCandidateError::Invalid("归档目标不在安装临时目录".to_string()))?;
        let mut components = relative_path.components().peekable();
        let mut parent = 0;
        while let Some(component) = components.next() {
            let component = component.as_os_str().to_string_lossy();
            #[cfg(windows)]
            let component = crate::instance::windows_ordinal_case_key(&component);
            #[cfg(not(windows))]
            let component = component.into_owned();
            let directory = directory || components.peek().is_some();
            let next_id = self.entries.len() + 1;
            // 记录显式与隐式父目录，先发现文件和目录冲突，避免误报为本机写入失败。
            match self.entries.entry((parent, component)) {
                Entry::Vacant(entry) => parent = entry.insert((next_id, directory)).0,
                Entry::Occupied(entry) if directory && entry.get().1 => parent = entry.get().0,
                Entry::Occupied(_) => {
                    return Err(ArchiveCandidateError::Invalid(format!(
                        "归档内路径冲突: {relative}"
                    )));
                }
            }
        }
        Ok(path)
    }
}

pub(crate) fn extract_archive_entry(
    entry: &mut zip::read::ZipFile<'_>,
    path: &std::path::Path,
    cancel_name: Option<&str>,
) -> Result<(), ArchiveCandidateError> {
    extract_archive_entry_with_progress(entry, path, cancel_name, || {})
}

pub(crate) fn extract_archive_entry_with_progress(
    entry: &mut zip::read::ZipFile<'_>,
    path: &std::path::Path,
    cancel_name: Option<&str>,
    on_progress: impl FnMut(),
) -> Result<(), ArchiveCandidateError> {
    use ArchiveCandidateError::{Invalid, Local};

    crate::downloader::fs::ensure_managed_path_safe(path).map_err(Local)?;
    let directory = if entry.is_dir() {
        path
    } else {
        path.parent()
            .ok_or_else(|| Invalid("归档文件缺少父目录".to_string()))?
    };
    std::fs::create_dir_all(directory).map_err(|error| {
        if directory.ancestors().any(|path| path.is_file()) {
            Invalid(format!("归档内目录与文件冲突: {}", entry.name()))
        } else {
            Local(format!("创建归档临时目录失败: {error}"))
        }
    })?;
    if entry.is_dir() {
        return Ok(());
    }

    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists || path.is_dir() {
                Invalid(format!("归档内路径冲突: {}", entry.name()))
            } else {
                Local(format!("创建归档临时文件失败: {error}"))
            }
        })?;
    let size = entry.size();
    copy_archive_entry(
        entry,
        &mut output,
        size,
        &path.to_string_lossy(),
        cancel_name,
        on_progress,
    )
}

fn copy_archive_entry(
    input: &mut impl std::io::Read,
    output: &mut impl std::io::Write,
    declared_size: u64,
    name: &str,
    cancel_name: Option<&str>,
    mut on_progress: impl FnMut(),
) -> Result<(), ArchiveCandidateError> {
    let mut buffer = [0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        if is_download_cancelled(cancel_name) {
            return Err(ArchiveCandidateError::Local("用户取消解压".to_string()));
        }
        // 读到结尾才能让 ZIP 校验 CRC，同时限制实际写入不能超过条目声明。
        let count = input.read(&mut buffer).map_err(|error| {
            ArchiveCandidateError::Invalid(format!("解压归档条目 {name} 失败: {error}"))
        })?;
        if count == 0 {
            break;
        }
        written = written
            .checked_add(count as u64)
            .ok_or_else(|| ArchiveCandidateError::Invalid(format!("归档条目大小溢出: {name}")))?;
        if written > declared_size {
            return Err(ArchiveCandidateError::Invalid(format!(
                "归档条目 {name} 实际大小超过声明"
            )));
        }
        output.write_all(&buffer[..count]).map_err(|error| {
            ArchiveCandidateError::Local(format!("写入归档条目 {name} 失败: {error}"))
        })?;
        on_progress();
    }
    if written != declared_size {
        return Err(ArchiveCandidateError::Invalid(format!(
            "归档条目 {name} 实际大小与声明不符"
        )));
    }
    Ok(())
}

pub(super) fn extract_installer_archive(
    installer: &mut std::fs::File,
    temp_dir: &std::path::Path,
    loader_name: &str,
    cancel_name: &str,
) -> Result<(), ArchiveCandidateError> {
    use ArchiveCandidateError::{Invalid, Local};
    let mut archive = zip::ZipArchive::new(installer)
        .map_err(|e| Invalid(format!("读取 {loader_name} 安装器失败: {e}")))?;
    if archive.len() > MAX_INSTALLER_ARCHIVE_ENTRIES {
        return Err(Invalid(format!(
            "{loader_name} 安装器文件数量超过限制: {} > {MAX_INSTALLER_ARCHIVE_ENTRIES}",
            archive.len()
        )));
    }

    let mut declared_total = 0u64;
    let mut paths = ArchivePaths::default();
    let mut destinations = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        if crate::instance::is_cancelled(cancel_name) {
            return Err(Local("用户取消安装".to_string()));
        }
        let entry = archive
            .by_index(index)
            .map_err(|e| Invalid(format!("读取 {loader_name} 安装器条目失败: {e}")))?;
        let entry_size = entry.size();
        if entry_size > MAX_INSTALLER_ENTRY_SIZE {
            return Err(Invalid(format!(
                "{loader_name} 安装器单个文件超过限制: {} ({entry_size} bytes)",
                entry.name()
            )));
        }
        declared_total = declared_total
            .checked_add(entry_size)
            .ok_or_else(|| Invalid(format!("{loader_name} 安装器展开大小溢出")))?;
        if declared_total > MAX_INSTALLER_TOTAL_SIZE {
            return Err(Invalid(format!(
                "{loader_name} 安装器总展开大小超过限制: {declared_total} bytes"
            )));
        }

        destinations.push(paths.destination(temp_dir, entry.name(), entry.is_dir())?);
    }
    for (index, path) in destinations.iter().enumerate() {
        if crate::instance::is_cancelled(cancel_name) {
            return Err(Local("用户取消安装".to_string()));
        }
        let mut entry = archive
            .by_index(index)
            .map_err(|e| Invalid(format!("读取 {loader_name} 安装器条目失败: {e}")))?;
        extract_archive_entry(&mut entry, path, Some(cancel_name))?;
    }
    Ok(())
}

/// 按处理器的 `outputs` 校验文件，供缓存检查和运行后验证共用。
pub fn verify_processor_outputs(
    processor: &serde_json::Value,
    data_map: &std::collections::HashMap<String, String>,
    libs_dir: &std::path::Path,
    work_dir: &std::path::Path,
    loader_name: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
    let Some(outputs) = processor.get("outputs") else {
        return Ok(());
    };
    if outputs.is_null() {
        return Ok(());
    }
    let outputs = outputs
        .as_object()
        .ok_or_else(|| format!("{} processor outputs 格式错误", loader_name))?;
    for (raw_path, expected_value) in outputs {
        let expected_raw = expected_value
            .as_str()
            .ok_or_else(|| format!("{} processor 输出 SHA1 格式错误: {}", loader_name, raw_path))?;
        let path_text = resolve_data_arg(raw_path, data_map, libs_dir);
        let expected_sha1 = resolve_data_arg(expected_raw, data_map, libs_dir);
        if expected_sha1.len() != 40 || !expected_sha1.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(format!(
                "{} processor 输出 SHA1 无效: {} -> {}",
                loader_name, raw_path, expected_sha1
            ));
        }
        let output_path = std::path::PathBuf::from(&path_text);
        let output_path = if output_path.is_absolute() {
            output_path
        } else {
            work_dir.join(output_path)
        };
        crate::downloader::fs::ensure_managed_path_safe(&output_path)?;
        if !output_path.is_file() {
            return Err(format!(
                "{} processor 未生成输出文件: {}",
                loader_name,
                output_path.display()
            ));
        }
        if !processor_output_valid(&output_path, Some(&expected_sha1), None, cancel)? {
            return Err(format!(
                "{} processor 输出 SHA1 不匹配: {}",
                loader_name,
                output_path.display()
            ));
        }
    }
    Ok(())
}

fn processor_output_valid(
    path: &std::path::Path,
    sha1: Option<&str>,
    size: Option<u64>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<bool, String> {
    let valid = crate::downloader::fs::existing_file_ok_with_cancel(path, size, sha1, None, cancel)
        .unwrap_or(false)
        && (!needs_library_jar_check(path, sha1)
            || crate::downloader::fs::verify_jar_integrity(path, Some(cancel)).is_ok());
    // 缓存损坏可重新生成。读取哈希期间的停止信号必须终止安装。
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("用户取消安装".to_string());
    }
    Ok(valid)
}

pub fn get_jar_main_class(jar_path: &std::path::Path) -> Option<String> {
    let file = std::fs::File::open(jar_path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut entry = archive.by_name("META-INF/MANIFEST.MF").ok()?;
    let mut content = String::new();
    std::io::Read::read_to_string(&mut entry, &mut content).ok()?;
    for line in content.lines() {
        if line.starts_with("Main-Class:") {
            return Some(line.trim_start_matches("Main-Class:").trim().to_string());
        }
    }
    None
}

/// 合并同坐标、同适用规则的依赖，保留待实际 Java 架构确认的其他候选。
pub fn merge_libraries(existing_libs: &mut Vec<serde_json::Value>, new_libs: &[serde_json::Value]) {
    fn rules(library: &serde_json::Value) -> &[serde_json::Value] {
        library
            .get("rules")
            .and_then(|value| value.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    for new_lib in new_libs {
        let new_name = new_lib["name"].as_str().unwrap_or("");
        let new_key = library_merge_key(new_name);

        if let Some(new_key) = new_key {
            existing_libs.retain(|existing| {
                let name = existing["name"].as_str().unwrap_or("");
                library_merge_key(name).as_deref() != Some(new_key.as_str())
                    || rules(existing) != rules(new_lib)
            });
        }
        existing_libs.push(new_lib.clone());
    }
}

pub(crate) fn library_merge_key(name: &str) -> Option<String> {
    let MavenCoordinate { group, artifact, classifier, extension, .. } =
        parse_maven_coordinate(name)?;
    if group.is_empty() || artifact.is_empty() {
        return None;
    }
    Some(match classifier {
        Some(classifier) => format!("{group}:{artifact}:{classifier}:{extension}"),
        None => format!("{group}:{artifact}:{extension}"),
    })
}

pub fn empty_loader_json() -> serde_json::Value {
    serde_json::json!({
        "libraries": []
    })
}

fn validate_install_arguments(config: &serde_json::Value, label: &str) -> Result<(), String> {
    let Some(arguments) = config.get("arguments").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    if !arguments.is_object() {
        return Err(format!("{label}的 arguments 必须是 JSON 对象"));
    }
    for key in ["jvm", "game"] {
        if arguments.get(key).is_some_and(|value| !value.is_null() && !value.is_array()) {
            return Err(format!("{label}的 arguments.{key} 必须是数组"));
        }
    }
    Ok(())
}

pub fn merge_loader_install_result(
    base: &mut serde_json::Value,
    loader_json: &serde_json::Value,
) -> Result<(), String> {
    if !base.is_object() || !loader_json.is_object() {
        return Err("游戏和 Loader 配置必须是 JSON 对象".to_string());
    }
    // 在修改配置之前验证形状，保留使用 minecraftArguments 的旧版配置。
    validate_install_arguments(base, "游戏配置")?;
    validate_install_arguments(loader_json, "Loader 配置")?;
    if let Some(main_class) = loader_json.get("mainClass").and_then(|v| v.as_str()) {
        base["mainClass"] = serde_json::Value::String(main_class.to_string());
    }
    if let Some(loader) = loader_json.get("loader") {
        if !loader.is_null() {
            base["loader"] = loader.clone();
        }
    }
    // NeoForge 的运行产物不属于 JVM 类路径，但启动修复要读取安装器记录的校验数据。
    if let Some(runtime) = loader_json
        .get(neoforge::RUNTIME_METADATA)
        .filter(|value| value.is_object())
    {
        base[neoforge::RUNTIME_METADATA] = runtime.clone();
    }
    if let Some(minecraft_args) = loader_json
        .get("minecraftArguments")
        .and_then(|v| v.as_str())
    {
        base["minecraftArguments"] = serde_json::Value::String(minecraft_args.to_string());
        crate::instance::remove_empty_legacy_arguments(base);
    }
    if let Some(new_libs) = loader_json.get("libraries").and_then(|v| v.as_array()) {
        if !base.get("libraries").is_some_and(|v| v.is_array()) {
            base["libraries"] = serde_json::json!([]);
        }
        if let Some(existing_libs) = base["libraries"].as_array_mut() {
            merge_libraries(existing_libs, new_libs);
        }
    }
    if let Some(loader_args) = loader_json.get("arguments") {
        if !loader_args.is_null() {
            if base["arguments"].is_null() {
                base["arguments"] = serde_json::json!({"jvm": [], "game": []});
            }
            for key in ["jvm", "game"] {
                if let Some(values) = loader_args.get(key).and_then(|v| v.as_array()) {
                    if !base["arguments"].get(key).is_some_and(|v| v.is_array()) {
                        base["arguments"][key] = serde_json::json!([]);
                    }
                    if let Some(target) = base["arguments"][key].as_array_mut() {
                        target.extend(values.iter().cloned());
                    }
                }
            }
        }
    }
    Ok(())
}

fn wait_for_installed_client(
    path: &std::path::Path,
    cancel_name: &str,
    client_status: &std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<(), String> {
    // 下载线程在已验证的客户端发布后发送结果，失败或退出时解除处理器等待。
    loop {
        if crate::instance::is_cancelled(cancel_name) {
            return Err("用户取消安装".to_string());
        }
        match client_status.recv_timeout(std::time::Duration::from_millis(120)) {
            Ok(result) => break result?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("基础游戏安装线程退出，未完成版本 JAR 校验".to_string());
            }
        }
    }
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    let metadata = std::fs::File::open(path)
        .and_then(|file| file.metadata())
        .map_err(|error| format!("已发布的版本 JAR 无法读取: {error}"))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err("已发布的版本 JAR 为空或不是文件".to_string());
    }
    Ok(())
}

use crate::downloader::event::{DownloadEvent, DownloadOutcome};
use crate::downloader::{
    DownloadCandidate, DownloadEngineOptions, DownloadManager, DownloadRequest,
};
use crate::instance::{
    resolve_game_dir, safe_join, safe_path_name, strip_launcher_private_version_fields,
    validate_java_classpath_path, version_dir, version_json_path,
};
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{Emitter, Manager};

#[cfg(windows)]
type ForgeInstallationGuard = std::fs::File;
#[cfg(not(windows))]
type ForgeInstallationGuard = crate::downloader::manager::DestinationGuard;

fn lock_forge_installation(
    libraries: &std::path::Path,
    cancel_name: &str,
) -> Result<ForgeInstallationGuard, String> {
    // 同一物理目录的 Forge 和 NeoForge 共用一把锁，独立库目录可并行。
    let lock = libraries.join(".oaoi-forge-install.lock");
    let check = || {
        if crate::instance::is_cancelled(cancel_name) {
            return Err("用户取消安装".to_string());
        }
        Ok(())
    };
    #[cfg(windows)]
    return crate::transaction_lock::lock_process_file(&lock, check);
    #[cfg(not(windows))]
    return crate::downloader::manager::lock_destinations([lock.as_path()], check);
}
static DOWNLOAD_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const DOWNLOAD_TOTAL_TIMEOUT_SECS: u64 = 300;
const MAX_INSTALL_FILE_WITHOUT_SIZE: u64 = 1024 * 1024 * 1024;

pub(crate) type LoaderDownloadTask = (String, std::path::PathBuf, Option<String>, Option<u64>);

pub(crate) fn recover_processor_publication(
    libraries: &std::path::Path,
    cancel_name: Option<&str>,
) -> Result<(), String> {
    processors::recover_publication(libraries, || {
        if cancel_name.is_some_and(crate::instance::is_cancelled) {
            return Err("用户取消安装".to_string());
        }
        Ok(())
    })
}

pub(crate) fn recover_processor_publication_for_launch(
    libraries: &std::path::Path,
    launch_paths: &[std::path::PathBuf],
    cancel_name: Option<&str>,
) -> Result<(), String> {
    processors::recover_publication_for_launch(libraries, launch_paths, || {
        if cancel_name.is_some_and(crate::instance::is_cancelled) {
            return Err("用户取消启动修复".to_string());
        }
        Ok(())
    })
}

pub(super) fn is_sha1_digest(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn install_artifact_url(url: &str) -> Result<String, String> {
    let mut url = reqwest::Url::parse(url).map_err(|error| format!("安装下载地址无效: {error}"))?;
    if url.scheme() == "http" {
        url.set_scheme("https")
            .map_err(|()| "无法为旧版下载地址启用 HTTPS".to_string())?;
    }
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(format!("安装下载地址必须使用 HTTPS: {url}"));
    }
    Ok(url.into())
}

pub(crate) fn needs_library_jar_check(path: &std::path::Path, sha1: Option<&str>) -> bool {
    // 只有文件大小时，仍应校验 JAR 结构和归档内的校验和。
    !sha1.is_some_and(|sha1| is_sha1_digest(sha1.trim()))
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
}

fn loader_download_candidates(url: &str, use_mirror: bool) -> Vec<DownloadCandidate> {
    let preferred = mirror_url(url, use_mirror);
    let fallback = mirror_url(url, !use_mirror);
    let mut candidates = vec![DownloadCandidate::new(preferred.clone())];
    if fallback != preferred {
        candidates.push(DownloadCandidate::new(fallback));
    }
    candidates
}

pub(crate) fn loader_download_options(
    max_active_files: usize,
    max_connections_per_file: usize,
) -> DownloadEngineOptions {
    let mut options = DownloadEngineOptions::default();
    options.max_global_connections = DownloadEngineOptions::default_global_connection_limit();
    options.max_active_files = max_active_files.max(1);
    options.max_connections_per_file = max_connections_per_file.max(1);
    options
}

pub(crate) fn loader_download_request(
    url: &str,
    dest: &std::path::Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
    use_mirror: bool,
) -> DownloadRequest {
    let request_id = DOWNLOAD_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut request = DownloadRequest::new(
        format!("loader-download-{request_id}"),
        if expected_sha1.is_some_and(is_sha1_digest) {
            loader_download_candidates(url, use_mirror)
        } else {
            // 大小不能验证来源，缺摘要时保持元数据声明的发行方地址。
            vec![DownloadCandidate::new(url)]
        },
        dest,
    )
    // 旧库可能只有 Maven 坐标，仍限制实际写入量；可信的显式文件大小保持原样。
    .with_max_size(expected_size.unwrap_or(MAX_INSTALL_FILE_WITHOUT_SIZE));
    if let Some(sha1) = expected_sha1.filter(|sha1| !sha1.trim().is_empty()) {
        request = request.with_expected_sha1(sha1.trim().to_string());
    }
    if let Some(size) = expected_size {
        request = request.with_expected_size(size);
    }
    if needs_library_jar_check(dest, expected_sha1) {
        request = request.with_jar_validation();
    }
    request
}

pub(crate) fn loader_download_manager(
    options: DownloadEngineOptions,
    cancel_name: Option<&str>,
) -> Result<DownloadManager, String> {
    let pool = crate::instance::install_download_pool(
        cancel_name.unwrap_or("loader-download"),
        options.max_global_connections,
    );
    DownloadManager::with_options_and_pool(options, pool)
}

pub(crate) type LoaderDownloadGroup = (Vec<String>, std::path::PathBuf, Option<String>, Option<u64>);

pub(crate) fn dedupe_loader_download_tasks(
    tasks: Vec<LoaderDownloadTask>,
) -> Result<Vec<LoaderDownloadGroup>, String> {
    let mut groups = Vec::<LoaderDownloadGroup>::new();
    let mut destinations = std::collections::HashMap::new();
    for (url, dest, sha1, size) in tasks {
        let sha1 = sha1
            .as_deref()
            .map(str::trim)
            .filter(|hash| !hash.is_empty());
        if sha1.is_some_and(|hash| !is_sha1_digest(hash)) {
            return Err(format!("依赖库 SHA-1 无效: {}", dest.display()));
        }
        let index = *destinations
            .entry(crate::downloader::manager::destination_key(&dest))
            .or_insert_with(|| {
                let index = groups.len();
                groups.push((Vec::new(), dest, None, None));
                index
            });
        let (urls, target, expected_sha1, expected_size) = &mut groups[index];
        if let (Some(previous), Some(current)) = (expected_sha1.as_deref(), sha1) {
            if !previous.eq_ignore_ascii_case(current) {
                return Err(format!("同一依赖库的 SHA-1 声明冲突: {}", target.display()));
            }
        }
        if let (Some(previous), Some(current)) = (*expected_size, size) {
            if previous != current {
                return Err(format!("同一依赖库的大小声明冲突: {}", target.display()));
            }
        }
        // 更强的声明使用自己的下载地址。同一可信摘要的多个地址才组成备用源。
        if expected_sha1.is_none() && sha1.is_some() {
            urls.clear();
            *expected_sha1 = sha1.map(str::to_ascii_lowercase);
        }
        let url = url.trim();
        if !url.is_empty() {
            if sha1.is_some() {
                if !urls.iter().any(|existing| existing == url) {
                    urls.push(url.to_string());
                }
            } else if expected_sha1.is_none() {
                if urls.is_empty() {
                    urls.push(url.to_string());
                } else if expected_size.is_none() && size.is_some() {
                    urls[0] = url.to_string();
                }
            }
        }
        *expected_size = expected_size.or(size);
    }
    Ok(groups)
}

fn map_loader_download_error(error: String, cancel_name: Option<&str>) -> String {
    if is_download_cancelled(cancel_name) || error.contains("cancelled") {
        "用户取消下载".to_string()
    } else {
        error
    }
}

fn cancellable_request_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("oaoi-json-request")
                .enable_all()
                .build()
                .map_err(|error| format!("创建请求运行时失败: {}", error))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// 读取可授权安装内容的发行方响应，限制体积并拒绝明文重定向。
pub(crate) fn fetch_install_bytes(
    url: &str,
    cancel_name: Option<&str>,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    fetch_install_bytes_with_redirect(url, cancel_name, timeout, max_bytes, false)
}

fn fetch_install_bytes_with_redirect(
    url: &str,
    cancel_name: Option<&str>,
    timeout: std::time::Duration,
    max_bytes: usize,
    same_origin: bool,
) -> Result<Vec<u8>, String> {
    if is_download_cancelled(cancel_name) {
        return Err("用户取消安装".to_string());
    }
    let redirects = reqwest::redirect::Policy::default();
    let client = reqwest::Client::builder()
        .use_rustls_tls()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if same_origin
                && attempt
                    .previous()
                    .first()
                    .is_some_and(|initial| initial.origin() != attempt.url().origin())
            {
                return attempt.error("安装元数据不能重定向到其他站点");
            }
            redirects.redirect(attempt)
        }))
        .connect_timeout(timeout.min(std::time::Duration::from_secs(15)))
        .timeout(timeout)
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|error| format!("创建安装元数据客户端失败: {error}"))?;
    cancellable_request_runtime()?.block_on(async {
        let request = async {
            let mut response = client
                .get(url)
                .header(reqwest::header::ACCEPT_ENCODING, "identity")
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|error| format!("请求 {url} 失败: {error}"))?;
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| format!("读取 {url} 失败: {error}"))?
            {
                if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
                    return Err(format!("安装元数据响应过大: {url}"));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        };
        tokio::pin!(request);
        loop {
            tokio::select! {
                result = &mut request => return result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                    if is_download_cancelled(cancel_name) {
                        return Err("用户取消安装".to_string());
                    }
                }
            }
        }
    })
}

pub fn fetch_json_request_cancelable(
    _http: &reqwest::blocking::Client,
    method: reqwest::Method,
    url: &str,
    headers: Vec<(String, String)>,
    body: Option<serde_json::Value>,
    cancel_name: &str,
    request_timeout: std::time::Duration,
) -> Result<serde_json::Value, String> {
    if crate::instance::is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string());
    }

    let client = reqwest::Client::builder()
        .use_rustls_tls()
        .connect_timeout(request_timeout.min(std::time::Duration::from_secs(15)))
        .timeout(request_timeout)
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|error| format!("创建请求客户端失败: {}", error))?;
    let url = url.to_string();
    let cancel_name = cancel_name.to_string();
    cancellable_request_runtime()?.block_on(async move {
        let request_future = async move {
            let mut request = client.request(method, &url);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request
                .send()
                .await
                .map_err(|error| format!("请求失败: {}", error))?
                .error_for_status()
                .map_err(|error| format!("HTTP 请求失败: {}", error))?;
            response
                .json::<serde_json::Value>()
                .await
                .map_err(|error| format!("解析响应失败: {}", error))
        };
        tokio::pin!(request_future);
        loop {
            tokio::select! {
                result = &mut request_future => return result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                    if crate::instance::is_cancelled(&cancel_name) {
                        return Err("用户取消安装".to_string());
                    }
                }
            }
        }
    })
}

pub fn run_java_process_cancelable(
    java_path: &str,
    classpath: &str,
    main_class: &str,
    args: &[String],
    current_dir: &std::path::Path,
    cancel_name: &str,
) -> Result<(), String> {
    let cancelled = || crate::instance::is_cancelled(cancel_name);
    if cancelled() {
        return Err("用户取消安装".to_string());
    }

    let mut arguments = vec!["-cp".to_string(), classpath.to_string(), main_class.to_string()];
    arguments.extend_from_slice(args);
    #[cfg(windows)]
    let prepared = crate::launch::arguments::prepare_launch_arguments(java_path, &arguments, 1, &[], current_dir)?;
    #[cfg(windows)]
    let arguments = &prepared.args;
    // 临时参数文件与本次处理器同寿命，旧 Java 自动使用清单 JAR。
    let mut command = std::process::Command::new(java_path);
    command
        .args(arguments)
        .current_dir(current_dir)
        .stdin(std::process::Stdio::null());
    // 处理器持有 Forge/NeoForge 共享安装锁，必须有明确截止时间。
    let timeout = std::time::Duration::from_secs(10 * 60);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command
            .creation_flags(0x08000000)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output =
            crate::java_detect::run_bounded_java_process(&mut command, timeout, &cancelled)?;
        if !output.status.success() {
            return Err(format!(
                "Java 处理器退出失败: {}{}",
                output.status,
                crate::java_detect::java_process_diagnostic(&output.stdout, &output.stderr)
            ));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = command
            .spawn()
            .map_err(|error| format!("启动 Java 处理器失败: {error}"))?;
        let started = std::time::Instant::now();
        loop {
            if cancelled() || started.elapsed() >= timeout {
                if child.kill().is_ok() {
                    let _ = child.wait();
                }
                return Err(if cancelled() {
                    "用户取消安装".to_string()
                } else {
                    "Java 处理器执行超时".to_string()
                });
            }
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => return Err(format!("Java 处理器退出失败: {status}")),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(200)),
                Err(error) => {
                    if child.kill().is_ok() {
                        let _ = child.wait();
                    }
                    return Err(format!("等待 Java 处理器失败: {error}"));
                }
            }
        }
    }
}

pub fn mirror_url(url: &str, use_mirror: bool) -> String {
    if !use_mirror {
        return url.to_string();
    }
    url.replace(
        "https://piston-meta.mojang.com",
        "https://bmclapi2.bangbang93.com",
    )
    .replace(
        "https://piston-data.mojang.com",
        "https://bmclapi2.bangbang93.com",
    )
    .replace(
        "https://launchermeta.mojang.com",
        "https://bmclapi2.bangbang93.com",
    )
    .replace(
        "https://launcher.mojang.com",
        "https://bmclapi2.bangbang93.com",
    )
    .replace(
        "https://libraries.minecraft.net",
        "https://bmclapi2.bangbang93.com/maven",
    )
    .replace(
        "https://resources.download.minecraft.net",
        "https://bmclapi2.bangbang93.com/assets",
    )
    .replace(
        "https://maven.minecraftforge.net",
        "https://bmclapi2.bangbang93.com/maven",
    )
    .replace(
        "https://files.minecraftforge.net/maven",
        "https://bmclapi2.bangbang93.com/maven",
    )
    .replace(
        "https://maven.fabricmc.net",
        "https://bmclapi2.bangbang93.com/maven",
    )
    .replace(
        "https://maven.neoforged.net/releases",
        "https://bmclapi2.bangbang93.com/maven",
    )
    .replace(
        "https://maven.quiltmc.org/repository/release",
        "https://bmclapi2.bangbang93.com/maven",
    )
}

pub fn download_file_if_needed_cancelable(
    _http: &reqwest::blocking::Client,
    url: &str,
    dest: &std::path::Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
    use_mirror: bool,
    cancel_name: Option<&str>,
) -> Result<bool, String> {
    if is_download_cancelled(cancel_name) {
        return Err("用户取消下载".to_string());
    }

    let options = loader_download_options(1, 16);
    let manager = loader_download_manager(options, cancel_name)?;
    let _registration =
        cancel_name.map(|name| crate::instance::register_download_manager(name, &manager));
    let url = install_artifact_url(url)?;
    let request = loader_download_request(&url, dest, expected_sha1, expected_size, use_mirror);
    manager
        .download_one(request, |_| {})
        .map(|result| !result.url.is_empty())
        .map_err(|error| map_loader_download_error(error, cancel_name))
}

struct LoaderInstallerStaging {
    instance: std::path::PathBuf,
    directory: std::path::PathBuf,
}

impl LoaderInstallerStaging {
    fn create(inst_dir: &std::path::Path) -> Result<Self, String> {
        crate::downloader::fs::ensure_managed_path_safe(inst_dir)?;
        let instance = inst_dir.canonicalize()
            .map_err(|error| format!("确认加载器实例目录失败: {error}"))?;
        // 安装器、分片和解包目录属于本次任务，不能与实例根的客户端 JAR 重名。
        let directory = inst_dir.join(format!(".oaoi-loader-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&directory)
            .map_err(|error| format!("创建加载器临时目录失败: {error}"))?;
        Ok(Self { instance, directory })
    }
}

impl Drop for LoaderInstallerStaging {
    fn drop(&mut self) {
        // 安装期间目录被移走或替换为链接时，不递归清理新的位置。
        if crate::downloader::fs::ensure_managed_path_safe(&self.directory).is_err() {
            return;
        }
        if let Ok(resolved) = self.directory.canonicalize() {
            if resolved.parent() == Some(self.instance.as_path()) {
                let _ = std::fs::remove_dir_all(resolved);
            }
        }
    }
}

pub(super) fn download_loader_installer(
    url: &str,
    installer_path: &std::path::Path,
    temp_dir: &std::path::Path,
    loader_name: &str,
    mc_version: &str,
    loader_version: &str,
    use_mirror: bool,
    cancel_name: &str,
    on_progress: impl Fn(u64, Option<u64>) + Send + Sync + 'static,
) -> Result<(serde_json::Value, Option<serde_json::Value>, std::fs::File), String> {
    use std::io::{Seek, SeekFrom};
    use ArchiveCandidateError::{Invalid, Local};
    crate::downloader::fs::prepare_parent(installer_path)?;
    crate::downloader::fs::ensure_managed_path_safe(temp_dir)?;
    let options = loader_download_options(1, 16);
    let manager = loader_download_manager(options, Some(cancel_name))?;
    let _registration = crate::instance::register_download_manager(cancel_name, &manager);
    let on_progress = std::sync::Arc::new(on_progress);
    // 镜像只能提供由发行方 Maven 摘要约束的同一份安装器。
    let checksum_url = format!("{url}.sha1");
    let expected_sha1 = fetch_install_bytes(
        &checksum_url,
        Some(cancel_name),
        std::time::Duration::from_secs(8),
        1024,
    )
    .ok()
    .and_then(|bytes| {
        let hash = std::str::from_utf8(&bytes)
            .ok()?
            .split_whitespace()
            .next()?;
        is_sha1_digest(hash).then(|| hash.to_string())
    });
    if is_download_cancelled(Some(cancel_name)) {
        return Err("用户取消安装".to_string());
    }
    let candidates = if expected_sha1.is_some() {
        loader_download_candidates(url, use_mirror)
    } else {
        vec![DownloadCandidate::new(url)]
    };
    try_archive_candidates(
        candidates,
        Some(cancel_name),
        |candidate, retry, alternate_source_available| {
            let request = retry.map(|request| *request).unwrap_or_else(|| {
                let request_id = DOWNLOAD_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let request = DownloadRequest::new(
                    format!("loader-installer-{request_id}"),
                    vec![candidate],
                    installer_path,
                )
                .with_max_size(MAX_INSTALLER_TOTAL_SIZE)
                .without_resume();
                match expected_sha1.as_deref() {
                    Some(sha1) => request.with_expected_sha1(sha1),
                    None => request,
                }
            }).with_alternate_source(alternate_source_available);
            let callback = on_progress.clone();
            let download = manager
                .download_one_with_source_wait(request, false, move |event| match event {
                    DownloadEvent::Progress(progress) => {
                        callback(progress.downloaded, progress.total)
                    }
                    DownloadEvent::FileFinished(result) => {
                        callback(result.bytes, Some(result.bytes))
                    }
                    _ => {}
                })
                .map_err(archive_download_error)?;
            std::fs::create_dir(temp_dir)
                .map_err(|error| Local(format!("创建 {loader_name} 临时目录失败: {error}")))?;
            let unpacked = (|| {
                // 摘要验证、解包和后续处理器都使用同一代安装器。
                let mut installer = crate::downloader::fs::open_stable_read(installer_path)
                    .map_err(Local)?;
                let bytes = installer.metadata().map_err(|error| Local(error.to_string()))?.len();
                if bytes != download.bytes {
                    return Err(Invalid(format!("{loader_name} 安装器在下载后发生变化")));
                }
                if let Some(expected) = expected_sha1.as_deref() {
                    let cancel = crate::instance::install_cancel_flag(cancel_name);
                    let sha1 = crate::downloader::fs::hash_reader_sha1(&mut installer, cancel.as_deref())
                        .map_err(Local)?;
                    if !sha1.eq_ignore_ascii_case(expected) {
                        return Err(Invalid(format!("{loader_name} 安装器 SHA-1 校验失败")));
                    }
                    installer.seek(SeekFrom::Start(0)).map_err(|error| Local(error.to_string()))?;
                }
                extract_installer_archive(&mut installer, temp_dir, loader_name, cancel_name)?;
                let (config, profile) = read_loader_installer_config(
                    temp_dir,
                    loader_name,
                    mc_version,
                    loader_version,
                )?;
                Ok((config, profile, installer))
            })();

            if matches!(&unpacked, Err(Invalid(_))) {
                // 候选校验失败时只清理本轮创建的安装器和同级临时目录。
                crate::downloader::fs::ensure_managed_path_safe(temp_dir).map_err(Local)?;
                let parent = installer_path
                    .parent()
                    .ok_or_else(|| Local("安装器路径缺少父目录".to_string()))?
                    .canonicalize()
                    .map_err(|error| Local(error.to_string()))?;
                let resolved = temp_dir
                    .canonicalize()
                    .map_err(|error| Local(error.to_string()))?;
                if resolved.parent() != Some(parent.as_path()) {
                    return Err(Local("安装器临时目录不属于当前实例".to_string()));
                }
                std::fs::remove_dir_all(&resolved)
                    .map_err(|error| Local(format!("清理失效的安装器临时目录失败: {error}")))?;
                std::fs::remove_file(installer_path)
                    .map_err(|error| Local(format!("清理失效的安装器文件失败: {error}")))?;
            }
            unpacked
        },
    )
}

fn read_loader_installer_config(
    directory: &std::path::Path,
    loader_name: &str,
    mc_version: &str,
    loader_version: &str,
) -> Result<(serde_json::Value, Option<serde_json::Value>), ArchiveCandidateError> {
    use ArchiveCandidateError::Invalid;
    let profile = read_installer_json(&directory.join("install_profile.json"))?;
    let version = read_installer_json(&directory.join("version.json"))?
        .or_else(|| {
            if loader_name == "Forge" {
                profile.as_ref()?.get("versionInfo").cloned()
            } else {
                None
            }
        })
        .filter(|version| {
            version["mainClass"]
                .as_str()
                .is_some_and(|value| !value.trim().is_empty())
        })
        .ok_or_else(|| Invalid(format!("{loader_name} 安装器缺少有效的版本配置")))?;
    validate_installer_game_version(&version, profile.as_ref(), loader_name, mc_version)?;
    validate_installer_loader_version(
        &version,
        profile.as_ref(),
        loader_name,
        mc_version,
        loader_version,
    )?;
    Ok((version, profile))
}

fn validate_installer_loader_version(
    version: &serde_json::Value,
    profile: Option<&serde_json::Value>,
    loader_name: &str,
    mc_version: &str,
    loader_version: &str,
) -> Result<(), ArchiveCandidateError> {
    use ArchiveCandidateError::Invalid;

    let (group, artifact, expected) = if loader_name == "Forge" {
        (
            "net.minecraftforge",
            "forge",
            format!("{mc_version}-{loader_version}"),
        )
    } else {
        let (artifact, version) =
            neoforge::neoforge_installer_maven(mc_version, loader_version).map_err(Invalid)?;
        ("net.neoforged", artifact, version)
    };

    let mut found_primary = false;
    let profile_paths = profile.into_iter().flat_map(|profile| {
        [
            profile["path"].as_str(),
            profile["install"]["path"].as_str(),
        ]
        .into_iter()
        .flatten()
    });
    let library_names = std::iter::once(version)
        .chain(profile)
        .filter_map(|value| value["libraries"].as_array())
        .flatten()
        .filter_map(|lib| lib["name"].as_str());
    for coordinate in profile_paths.chain(library_names) {
        let mut parts = coordinate.split(':');
        let (Some(actual_group), Some(actual_artifact)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !matches!(
            (actual_group, actual_artifact),
            ("net.minecraftforge" | "net.neoforged", "forge") | ("net.neoforged", "neoforge")
        ) {
            continue;
        }
        let actual_version = parts
            .next()
            .map(|value| value.strip_suffix("@jar").unwrap_or(value));
        if actual_group != group
            || actual_artifact != artifact
            || actual_version != Some(expected.as_str())
        {
            return Err(Invalid(format!(
                "{loader_name} 安装器主库 {coordinate} 与所选版本 {loader_version} 不匹配"
            )));
        }
        found_primary = true;
    }

    if found_primary {
        return Ok(());
    }

    // 没有主库坐标时用官方版本 ID 确认，兼容旧版 Forge 的大写 Forge 和无分隔写法。
    let ids = [
        version["id"].as_str(),
        profile.and_then(|value| value["version"].as_str()),
    ];
    let matches_id = ids.into_iter().flatten().any(|id| {
        if loader_name == "Forge" {
            id.eq_ignore_ascii_case(&format!("{mc_version}-forge-{loader_version}"))
                || id.eq_ignore_ascii_case(&format!("{mc_version}-Forge{loader_version}"))
        } else {
            id == format!("neoforge-{expected}")
                || id == format!("{mc_version}-neoforge-{expected}")
        }
    });
    if matches_id {
        Ok(())
    } else {
        Err(Invalid(format!(
            "{loader_name} 安装器未声明所选版本 {loader_version}"
        )))
    }
}

fn validate_installer_game_version(
    version: &serde_json::Value,
    profile: Option<&serde_json::Value>,
    loader_name: &str,
    mc_version: &str,
) -> Result<(), ArchiveCandidateError> {
    let declarations = [
        version["inheritsFrom"].as_str(),
        profile.and_then(|profile| profile["minecraft"].as_str()),
        profile.and_then(|profile| profile["install"]["minecraft"].as_str()),
    ];
    let mut has_version = false;
    for declared in declarations.into_iter().flatten() {
        has_version = true;
        if declared != mc_version {
            return Err(ArchiveCandidateError::Invalid(format!(
                "{loader_name} 安装器属于 Minecraft {declared}，与所选 {mc_version} 不匹配"
            )));
        }
    }
    if loader_name == "NeoForge" && !has_version {
        return Err(ArchiveCandidateError::Invalid(
            "NeoForge 安装器未声明 Minecraft 版本".to_string(),
        ));
    }
    Ok(())
}

fn read_installer_json(
    path: &std::path::Path,
) -> Result<Option<serde_json::Value>, ArchiveCandidateError> {
    use std::io::Read;
    use ArchiveCandidateError::{Invalid, Local};
    const MAX_PROFILE_BYTES: u64 = 16 * 1024 * 1024;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Local(format!(
                "读取安装器配置失败 {}: {error}",
                path.display()
            )))
        }
    };
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Local(format!("读取安装器配置失败 {}: {error}", path.display())))?;
    if bytes.len() as u64 > MAX_PROFILE_BYTES {
        return Err(Invalid(format!("安装器配置过大: {}", path.display())));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| Invalid(format!("解析安装器配置失败 {}: {error}", path.display())))
}

pub fn download_file_with_progress<F>(
    _http: &reqwest::blocking::Client,
    url: &str,
    dest: &std::path::Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
    use_mirror: bool,
    cancel_name: Option<&str>,
    on_progress: F,
) -> Result<bool, String>
where
    F: FnMut(u64, Option<u64>) + Send + 'static,
{
    if is_download_cancelled(cancel_name) {
        return Err("用户取消下载".to_string());
    }

    let options = loader_download_options(1, 16);
    let manager = loader_download_manager(options, cancel_name)?;
    let _registration =
        cancel_name.map(|name| crate::instance::register_download_manager(name, &manager));
    let url = install_artifact_url(url)?;
    let request = loader_download_request(&url, dest, expected_sha1, expected_size, use_mirror);
    let callback = std::sync::Arc::new(std::sync::Mutex::new(on_progress));
    let callback_for_event = callback.clone();
    manager
        .download_one(request, move |event| match event {
            DownloadEvent::Progress(progress) => {
                if let Ok(mut callback) = callback_for_event.lock() {
                    callback(progress.downloaded, progress.total);
                }
            }
            DownloadEvent::FileFinished(result) => {
                if let Ok(mut callback) = callback_for_event.lock() {
                    callback(result.bytes, Some(result.bytes));
                }
            }
            _ => {}
        })
        .map(|result| !result.url.is_empty())
        .map_err(|error| map_loader_download_error(error, cancel_name))
}

pub(super) fn existing_file_ok(
    dest: &std::path::Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
) -> bool {
    crate::downloader::fs::existing_file_ok(
        dest,
        expected_size,
        expected_sha1.filter(|sha1| !sha1.trim().is_empty()),
    )
}

pub(super) fn copy_local_library_if_valid(
    source: &std::path::Path,
    dest: &std::path::Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
    cancel_name: &str,
) -> Result<bool, String> {
    let check_cancel = || {
        if crate::instance::is_cancelled(cancel_name) {
            Err("用户取消安装".to_string())
        } else {
            Ok(())
        }
    };
    use crate::downloader::fs;
    check_cancel()?;
    if let Some(digest) = expected_sha1.filter(|digest| is_sha1_digest(digest)) {
        if !fs::check_replacement_state(dest)? && fs::stable_sha1_matches(dest, expected_size, digest, None)? {
            check_cancel()?;
            return Ok(true);
        }
    }
    let _target = crate::downloader::manager::lock_destinations([dest], check_cancel)?;
    check_cancel()?;
    let pending = fs::check_replacement_state(dest)?;
    if expected_sha1.is_some_and(is_sha1_digest) {
        if pending && !dest.exists() {
            let backup = fs::replacement_backup_path(dest);
            if existing_file_ok(&backup, expected_sha1, expected_size) {
                fs::recover_interrupted_replace(dest)?;
            }
        }
        if existing_file_ok(dest, expected_sha1, expected_size) {
            fs::confirm_verified_replacement(dest);
            return Ok(true);
        }
    }
    crate::downloader::fs::ensure_managed_path_safe(dest)?;
    if let Some(parent) = dest.parent() {
        crate::downloader::fs::ensure_managed_path_safe(parent)?;
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建依赖库目录失败 {}: {}", parent.display(), e))?;
    }
    let tmp_path = unique_temp_path(dest);
    vanilla::copy_to_new_file(source, &tmp_path, check_cancel)?;
    let result = (|| {
        // 内置库来自已验证的安装器，旧归档可能没有额外的单文件摘要。
        if (expected_sha1.is_some() || expected_size.is_some())
            && !existing_file_ok(&tmp_path, expected_sha1, expected_size)
        {
            return Ok(false);
        }
        check_cancel()?;
        let cancel = crate::instance::install_cancel_flag(cancel_name)
            .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        if needs_library_jar_check(dest, expected_sha1)
            && fs::verify_jar_integrity(&tmp_path, Some(&cancel)).is_err()
        {
            check_cancel()?;
            return Ok(false);
        }
        fs::finalize_part_file_with_cancel(&tmp_path, dest, None, None, None, &cancel)
            .map_err(|error| map_loader_download_error(error, Some(cancel_name)))?;
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

fn is_download_cancelled(cancel_name: Option<&str>) -> bool {
    cancel_name.is_some_and(crate::instance::is_cancelled)
}

fn unique_temp_path(dest: &std::path::Path) -> std::path::PathBuf {
    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    let counter = DOWNLOAD_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dest.with_file_name(format!(
        ".{}.{}.{}.tmp",
        file_name,
        std::process::id(),
        counter
    ))
}

pub fn parallel_download(
    _http: &reqwest::blocking::Client,
    tasks: Vec<LoaderDownloadTask>,
    done: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    max_workers: usize,
    use_mirror: bool,
    cancel_name: Option<&str>,
) -> Result<(), String> {
    parallel_download_libraries(tasks, done, max_workers, use_mirror, cancel_name, None)
}

pub(super) fn parallel_install_libraries(
    app_handle: &tauri::AppHandle,
    tasks: Vec<LoaderDownloadTask>,
    done: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    max_workers: usize,
    use_mirror: bool,
    cancel_name: &str,
) -> Result<(), String> {
    parallel_download_libraries(
        tasks,
        done,
        max_workers,
        use_mirror,
        Some(cancel_name),
        Some(app_handle),
    )
}

fn parallel_download_libraries(
    tasks: Vec<LoaderDownloadTask>,
    done: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    max_workers: usize,
    use_mirror: bool,
    cancel_name: Option<&str>,
    installer: Option<&tauri::AppHandle>,
) -> Result<(), String> {
    if tasks.is_empty() {
        return Ok(());
    }
    let requested_task_count = tasks.len();
    if is_download_cancelled(cancel_name) {
        done.store(requested_task_count, Ordering::Relaxed);
        return Err("用户取消下载".to_string());
    }
    let tasks = dedupe_loader_download_tasks(tasks).map_err(|error| {
        done.store(requested_task_count, Ordering::Relaxed);
        error
    })?;

    // Loader 依赖使用多文件并发，安装器单文件可使用多连接。
    let options = loader_download_options(max_workers, 1);
    let manager = loader_download_manager(options, cancel_name).map_err(|error| {
        done.store(requested_task_count, Ordering::Relaxed);
        error
    })?;
    let _registration =
        cancel_name.map(|name| crate::instance::register_download_manager(name, &manager));
    let private_cache = installer.and_then(|app| app.path().app_local_data_dir().ok());
    let mut request_urls = std::collections::HashMap::new();
    let requests = tasks
        .iter()
        .map(|(urls, dest, sha1, size)| {
            let mut valid_urls = urls.iter().filter_map(|url| install_artifact_url(url).ok());
            let primary = valid_urls.next().ok_or_else(|| {
                format!("依赖库没有可用的 HTTPS 下载地址: {}", dest.display())
            })?;
            let mut request =
                loader_download_request(&primary, dest, sha1.as_deref(), *size, use_mirror);
            let mut seen = request.candidates.iter().map(|item| item.url.clone())
                .collect::<std::collections::HashSet<_>>();
            request.candidates.extend(valid_urls
                .flat_map(|url| loader_download_candidates(&url, use_mirror))
                .filter(|item| seen.insert(item.url.clone())));
            if installer.is_some() {
                // 旧游戏目录可能含无摘要的镜像缓存。只认发行方摘要或此前的本地记录。
                request = request.require_digest_for_cache().with_maven_cache(private_cache.as_deref());
            }
            request_urls.insert(request.id.clone(), primary);
            Ok(request)
        })
        .collect::<Result<Vec<_>, String>>()
        .map_err(|error| {
            done.store(requested_task_count, Ordering::Relaxed);
            error
        })?;
    let completed = std::sync::Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::<String>::new(),
    ));
    let completed_for_event = completed.clone();
    let done_for_event = done.clone();
    let outcomes = manager.download_many(requests, move |event| {
        let request_id = match event {
            DownloadEvent::FileFinished(result) => Some(result.request_id),
            DownloadEvent::FileFailed { request_id, .. } => Some(request_id),
            _ => None,
        };
        if let Some(request_id) = request_id {
            if completed_for_event.lock().unwrap().insert(request_id) {
                done_for_event.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    done.store(requested_task_count, Ordering::Relaxed);

    let mut errors = Vec::new();
    for outcome in outcomes {
        if let DownloadOutcome::Failed {
            request_id, error, ..
        } = outcome
        {
            let url = request_urls.get(&request_id).cloned().unwrap_or_default();
            errors.push(format!("{} -> {}", url, error));
        }
    }
    if is_download_cancelled(cancel_name) || errors.iter().any(|error| error.contains("cancelled"))
    {
        return Err("用户取消下载".to_string());
    }
    if errors.is_empty() {
        return Ok(());
    }

    let sample = errors
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    Err(format!("{} files failed: {}", errors.len(), sample))
}

pub fn library_rules_value_allowed(rules: Option<&serde_json::Value>) -> bool {
    crate::instance::library_rules_allowed_for_os(rules, "windows", None)
}

pub type EmitFn<'a> = Box<dyn Fn(&str, usize, usize, &str) + 'a>;

fn progress_tasks() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static TASKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    TASKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(crate) struct ProgressRegistration {
    key: String,
    pub(crate) id: String,
}

impl ProgressRegistration {
    pub(crate) fn new(key: &str, progress_id: Option<String>) -> Self {
        let id = progress_id
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("install-{:032x}", rand::random::<u128>()));
        progress_tasks()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(key.to_string(), id.clone());
        Self {
            key: key.to_string(),
            id,
        }
    }
}

impl Drop for ProgressRegistration {
    fn drop(&mut self) {
        let mut tasks = progress_tasks()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // 旧任务的终态发送完成后再清理，不能删除同一实例新一轮任务的标识。
        if tasks.get(&self.key) == Some(&self.id) {
            tasks.remove(&self.key);
        }
    }
}

struct InstallTaskRegistration(String);

impl Drop for InstallTaskRegistration {
    fn drop(&mut self) {
        crate::instance::unregister_cancel(&self.0);
    }
}

pub(crate) fn progress_task_id(cancel_name: &str) -> String {
    progress_tasks()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(cancel_name)
        .cloned()
        .unwrap_or_default()
}

pub fn make_emitter<'a>(
    app_handle: &'a tauri::AppHandle,
    inst_name: &'a str,
    cancel_name: &str,
) -> EmitFn<'a> {
    // 创建时捕获本轮标识，延迟回调不能被同名重试重新归属。
    let task_id = progress_task_id(cancel_name);
    Box::new(
        move |stage: &str, current: usize, total: usize, detail: &str| {
            let _ = app_handle.emit("install-progress", serde_json::json!({
            "task_id": task_id, "name": inst_name, "stage": stage, "current": current, "total": total, "detail": detail
        }));
        },
    )
}

#[derive(Debug, serde::Serialize)]
#[serde(untagged)]
pub enum CreateInstanceError {
    AccountExpired { kind: &'static str, message: String },
    Cancelled { kind: &'static str, message: &'static str },
    Message(String),
}

impl CreateInstanceError {
    fn cancelled() -> Self {
        Self::Cancelled {
            kind: "game-install-cancelled",
            message: "已取消安装",
        }
    }
}

impl From<String> for CreateInstanceError {
    fn from(message: String) -> Self {
        if message == crate::auth::GAME_DOWNLOAD_ACCOUNT_EXPIRED_MESSAGE {
            // 只有档案验证明确返回 401 才允许前端刷新凭据并重试安装。
            Self::AccountExpired {
                kind: "game-download-account-expired",
                message,
            }
        } else {
            Self::Message(message)
        }
    }
}

#[tauri::command]
pub async fn create_instance(
    app_handle: tauri::AppHandle,
    name: String,
    mc_version: String,
    meta_url: String,
    game_dir: String,
    loader_type: String,
    loader_version: String,
    java_path: String,
    java_mode: Option<String>,
    use_mirror: bool,
    online_account_access_token: Option<String>,
    online_account_uuid: Option<String>,
    progress_id: Option<String>,
) -> Result<String, CreateInstanceError> {
    if game_dir.trim().is_empty() {
        return Err("游戏目录不能为空，请先在设置中选择 Minecraft 目录"
            .to_string()
            .into());
    }
    let safe_name = safe_path_name(&name, "版本名")?;
    let resolved_game_dir = resolve_game_dir(&game_dir);
    validate_java_classpath_path(&resolved_game_dir, "游戏目录")?;
    validate_java_classpath_path(&version_dir(&resolved_game_dir, &safe_name), "版本目录")?;
    validate_loader_selection(&loader_type, &loader_version)?;
    let cancel_name = crate::instance::scoped_task_key(&game_dir, &safe_name);
    crate::instance::try_register_cancel_for_progress(
        &cancel_name, progress_id.as_deref(), Some(&game_dir),
    )?;
    let registration = InstallTaskRegistration(cancel_name.clone());
    let progress_registration = ProgressRegistration::new(&cancel_name, progress_id);
    let cancellation = crate::instance::install_cancel_token(&cancel_name)?;
    // 登记后再报告进度，界面从此刻起可以取消这次安装。
    let verified = if crate::auth::GAME_DOWNLOAD_REQUIRES_ACCOUNT {
        make_emitter(&app_handle, &safe_name, &cancel_name)(
            "verifying_account",
            0,
            0,
            "正在验证正版账号...",
        );
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(CreateInstanceError::cancelled()),
            result = crate::auth::ensure_game_download_allowed_async(
                online_account_access_token.as_deref(),
                online_account_uuid.as_deref(),
            ) => result,
        }
    } else {
        make_emitter(&app_handle, &safe_name, &cancel_name)(
            "starting",
            0,
            0,
            "正在准备安装游戏...",
        );
        Ok(())
    };
    if cancellation.is_cancelled() {
        return Err(CreateInstanceError::cancelled());
    }
    verified?;
    // 兼容旧前端的 metaUrl 参数，实际安装元数据由 Mojang 官方清单解析。
    drop(meta_url);
    let java_mode = parse_java_selection_mode(java_mode.as_deref());
    let name_clone = safe_name.clone();
    let worker_cancel_name = cancel_name.clone();
    let builder = std::thread::Builder::new();
    let started = builder.spawn(move || {
        let cancel_name = worker_cancel_name;
        let _progress_registration = progress_registration;
        eprintln!(
            "[install] 开始创建版本: {} (mc={}, loader={} {}, java={})",
            safe_name, mc_version, loader_type, loader_version, java_path
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            do_create_instance(
                &app_handle,
                &safe_name,
                &mc_version,
                &game_dir,
                &loader_type,
                &loader_version,
                &java_path,
                java_mode,
                use_mirror,
                &cancel_name,
            )
        }))
        .unwrap_or_else(|_| Err("版本安装线程异常退出".to_string().into()));
        let user_cancelled = matches!(
            crate::instance::install_stop_reason(&cancel_name),
            Some(crate::instance::InstallStopReason::UserCancelled)
        );
        // 安装执行结束后解除任务登记，再报告终态。
        drop(registration);
        if let Err(e) = result {
            let (stage, detail, retained_path) = e.terminal_event(user_cancelled);
            eprintln!("[install] {stage}: {detail}");
            let _ = app_handle.emit(
                "install-progress",
                serde_json::json!({
                    "task_id": _progress_registration.id, "name": safe_name, "stage": stage,
                    "current": 0, "total": 0, "detail": detail, "retained_path": retained_path,
                }),
            );
        } else {
            let _ = app_handle.emit(
                "install-progress",
                serde_json::json!({
                    "task_id": _progress_registration.id, "name": safe_name,
                    "stage": "done", "current": 1, "total": 1,
                    "detail": format!("版本 '{}' 创建完成！", safe_name)
                }),
            );
        }
    });
    started.map_err(|error| format!("创建版本安装线程失败: {error}"))?;
    Ok(format!("开始创建版本: {}", name_clone))
}

fn validate_loader_selection(loader_type: &str, loader_version: &str) -> Result<(), String> {
    match loader_type {
        "vanilla" => Ok(()),
        "fabric" | "forge" | "quilt" | "neoforge" => {
            if loader_version.trim().is_empty() {
                Err(format!("{} 缺少 Loader 版本", loader_type))
            } else {
                Ok(())
            }
        }
        "" => Err("缺少 Loader 类型".to_string()),
        other => Err(format!("不支持的 Loader 类型: {}", other)),
    }
}

fn remove_install_marker(marker: &std::path::Path) -> Result<(), String> {
    let mut last_error = String::new();
    for _ in 0..3 {
        match std::fs::remove_file(marker) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_error = error.to_string();
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
        }
    }

    // 已落盘的完成记录仍在原位，下次读取实例时可以验证并清除。
    Err(format!("移除安装标记失败: {last_error}"))
}

fn is_complete_version_json(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|json| {
            json.get("mainClass")
                .and_then(|value| value.as_str())
                .map(|value| !value.trim().is_empty())
        })
        .unwrap_or(false)
}

#[derive(Debug)]
pub(crate) struct UnfinishedInstanceCleanupError {
    pub(crate) retained_path: std::path::PathBuf,
    pub(crate) detail: String,
}

#[derive(Debug)]
struct InstanceInstallFailure {
    cause: String,
    cleanup: Option<UnfinishedInstanceCleanupError>,
}

impl From<String> for InstanceInstallFailure {
    fn from(cause: String) -> Self {
        Self {
            cause,
            cleanup: None,
        }
    }
}

impl InstanceInstallFailure {
    fn terminal_event(self, user_cancelled: bool) -> (&'static str, String, Option<String>) {
        if let Some(cleanup) = self.cleanup {
            return (
                "error",
                format!(
                    "安装目录清理失败：{}\n安装结果：{}",
                    cleanup.detail, self.cause
                ),
                Some(cleanup.retained_path.to_string_lossy().into_owned()),
            );
        }
        let stage = if user_cancelled { "cancelled" } else { "error" };
        (stage, self.cause, None)
    }
}

pub(crate) fn cleanup_unfinished_instance_directory(
    path: &std::path::Path,
    expected_marker: &str,
) -> Result<(), UnfinishedInstanceCleanupError> {
    let retired = move_unfinished_instance_directory(path, expected_marker).map_err(|detail| {
        UnfinishedInstanceCleanupError {
            retained_path: path.to_path_buf(),
            detail,
        }
    })?;
    let marker = retired.join(".oaoi_installing");
    crate::downloader::fs::ensure_managed_path_safe(&marker)
        .and_then(|()| {
            std::fs::remove_file(marker)
                .and_then(|()| std::fs::remove_dir(&retired))
                .map_err(|error| format!("清理中断安装的暂存目录失败: {error}"))
        })
        .map_err(|detail| UnfinishedInstanceCleanupError {
            retained_path: retired,
            detail,
        })
}

fn move_unfinished_instance_directory(
    path: &std::path::Path,
    expected_marker: &str,
) -> Result<std::path::PathBuf, String> {
    use crate::downloader::fs::ensure_managed_path_safe;

    let marker = path.join(".oaoi_installing");
    let check_owner = || {
        ensure_managed_path_safe(&marker)?;
        if std::fs::read_to_string(&marker).ok().as_deref() != Some(expected_marker) {
            return Err("安装恢复标记已变化，已保留目录".to_string());
        }
        Ok(())
    };
    check_owner()?;
    let read_path = |path: &std::path::Path| {
        path.canonicalize()
            .map_err(|error| format!("无法确认清理路径 {}: {error}", path.display()))
    };
    let original = read_path(path)?;
    for entry in std::fs::read_dir(path).map_err(|error| format!("扫描未完成安装失败: {error}"))?
    {
        let entry = entry.map_err(|error| format!("读取未完成安装目录项失败: {error}"))?;
        let name = entry.file_name();
        let is_marker = name.to_str().is_some_and(|name| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(".oaoi_installing")
            } else {
                name == ".oaoi_installing"
            }
        });
        if is_marker {
            continue;
        }
        let child = entry.path();
        check_owner()?;
        ensure_managed_path_safe(&child)?;
        if read_path(&child)?.parent() != Some(original.as_path()) {
            return Err(format!("拒绝清理实例目录之外的文件: {}", child.display()));
        }
        let kind = entry
            .file_type()
            .map_err(|error| format!("检查未完成安装文件失败: {error}"))?;
        if kind.is_dir() {
            std::fs::remove_dir_all(&child)
        } else {
            std::fs::remove_file(&child)
        }
        .map_err(|error| format!("清理未完成安装失败 {}: {error}", child.display()))?;
    }

    // 其他文件都已清理才释放实例名。移动失败时原目录和恢复标记保持在一起。
    check_owner()?;
    let versions = path.parent().ok_or("实例缺少版本目录")?;
    let game = versions.parent().ok_or("实例缺少游戏目录")?;
    let staging = game.join("launcher-data").join("instance-staging");
    ensure_managed_path_safe(&staging)?;
    std::fs::create_dir_all(&staging)
        .map_err(|error| format!("创建中断安装暂存目录失败: {error}"))?;
    ensure_managed_path_safe(&staging)?;
    if original != read_path(path)?
        || original.parent() != Some(read_path(versions)?.as_path())
        || !read_path(&staging)?.starts_with(read_path(game)?)
    {
        return Err("安装清理路径发生变化，已保留实例目录".to_string());
    }
    let retired = staging.join(format!("{:032x}", rand::random::<u128>()));
    #[cfg(windows)]
    let moved = crate::windows_paths::move_path_to_vacant_name(path, &retired);
    #[cfg(not(windows))]
    let moved = std::fs::rename(path, &retired);
    moved.map_err(|error| format!("无法移出中断的安装目录，已保留恢复标记: {error}"))?;
    Ok(retired)
}

struct InstanceInstallDirectory {
    path: std::path::PathBuf,
    marker_path: std::path::PathBuf,
    final_json: std::path::PathBuf,
    marker_contents: String,
    settled: bool,
}

impl InstanceInstallDirectory {
    fn create(
        game_dir: &std::path::Path,
        name: &str,
        mc_version: &str,
        cancel_name: Option<&str>,
    ) -> Result<Self, String> {
        let name = safe_path_name(name, "版本名")?;
        let path = version_dir(game_dir, &name);
        validate_java_classpath_path(game_dir, "游戏目录")?;
        validate_java_classpath_path(&path, "版本目录")?;
        let parent = path.parent().ok_or("版本目录缺少父目录")?;
        // 首次创建父目录前检查整条路径，避免 Windows 目录联接将安装写到别处。
        crate::downloader::fs::ensure_managed_path_safe(&path)?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建版本父目录失败: {}", error))?;
        crate::downloader::fs::ensure_managed_path_safe(&path)?;
        let marker_contents = crate::instance::instance_install_marker(&format!(
            "version={mc_version}\ntransaction={:032x}",
            rand::random::<u128>()
        ));
        crate::instance::create_pending_instance_directory(&path, &marker_contents, cancel_name)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    format!("版本 '{}' 已存在，请换一个名称！", name)
                } else {
                    format!("创建带安装标记的版本目录失败: {}", error)
                }
            })?;
        Ok(Self {
            marker_path: path.join(".oaoi_installing"),
            final_json: version_json_path(&path, &name),
            path,
            marker_contents,
            settled: false,
        })
    }

    fn cleanup(&self) -> Result<(), UnfinishedInstanceCleanupError> {
        let safe = crate::downloader::fs::ensure_managed_path_safe(&self.final_json);
        if safe.is_ok() {
            if std::fs::symlink_metadata(&self.path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(());
            }
            if is_complete_version_json(&self.final_json) {
                // 最终 JSON 已发布时保留已安装文件，恢复流程会验证并移除旧标记。
                return Ok(());
            }
        }
        cleanup_unfinished_instance_directory(&self.path, &self.marker_contents)
    }

    fn finish(mut self, result: Result<String, String>) -> Result<String, InstanceInstallFailure> {
        self.settled = true;
        result.map_err(|cause| InstanceInstallFailure {
            cause,
            cleanup: self.cleanup().err(),
        })
    }
}

impl Drop for InstanceInstallDirectory {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if let Err(error) = self.cleanup() {
            eprintln!(
                "[install] 清理未完成目录失败 {}: {}",
                error.retained_path.display(),
                error.detail
            );
        }
    }
}

pub(crate) fn write_version_json_atomic(
    path: &std::path::Path,
    value: &serde_json::Value,
) -> Result<(), String> {
    use std::io::Write;

    crate::downloader::fs::ensure_managed_path_safe(path)?;
    let parent = path.parent().ok_or("版本配置缺少父目录")?;
    let temporary = parent.join(format!(".oaoi-version-{:032x}.tmp", rand::random::<u128>()));
    let content = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("序列化版本配置失败: {}", error))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("创建临时版本配置失败: {}", error))?;

    let result = (|| -> Result<(), String> {
        file.write_all(&content)
            .map_err(|error| format!("写入临时版本配置失败: {}", error))?;
        file.sync_all()
            .map_err(|error| format!("同步临时版本配置失败: {}", error))?;
        drop(file);
        // 版本配置和提交标记都要持久化，否则断电后可能只剩下标记。
        crate::downloader::fs::ensure_managed_path_safe(path)?;
        crate::downloader::fs::replace_file_atomically(&temporary, path)
            .map_err(|error| format!("替换最终版本配置失败: {}", error))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

struct LoaderInstallTask {
    handle: Option<std::thread::JoinHandle<Result<serde_json::Value, String>>>,
    cancel_name: String,
}

impl Drop for LoaderInstallTask {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // 父线程异常退出时先让 Loader 停止写入，再允许清理实例。
            let _ = crate::instance::abort_install_task(&self.cancel_name, "安装阶段异常退出");
            let _ = handle.join();
        }
    }
}

fn join_loader_install(mut task: LoaderInstallTask) -> Result<serde_json::Value, String> {
    let handle = task.handle.take().ok_or("Loader 安装线程已结束")?;
    match handle.join() {
        Ok(result) => result,
        Err(_) => Err("Loader 安装线程异常退出".to_string()),
    }
}

fn spawn_loader_install(
    app_handle: &tauri::AppHandle,
    name: &str,
    mc_version: &str,
    java_major: Option<u32>,
    game_dir_input: &str,
    loader_type: &str,
    loader_version: &str,
    java_path: &str,
    java_mode: JavaSelectionMode,
    game_dir: &std::path::Path,
    inst_dir: &std::path::Path,
    http: &reqwest::blocking::Client,
    use_mirror: bool,
    cancel_name: &str,
    client_status: std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<Option<LoaderInstallTask>, String> {
    if loader_type == "vanilla" {
        return Ok(None);
    }
    let app_handle = app_handle.clone();
    let name = name.to_string();
    let mc_version = mc_version.to_string();
    let game_dir_input = game_dir_input.to_string();
    let loader_type = loader_type.to_string();
    let loader_version = loader_version.to_string();
    let java_path = java_path.to_string();
    let game_dir = game_dir.to_path_buf();
    let inst_dir = inst_dir.to_path_buf();
    let http = http.clone();
    let task_name = cancel_name.to_string();
    let cancel_name = task_name.clone();
    let builder = std::thread::Builder::new();
    let handle = builder.spawn(move || {
        let result = (|| -> Result<serde_json::Value, String> {
            let mut loader_json = empty_loader_json();
            let resolve_processor_java = || resolve_loader_java_for_install(
                &app_handle,
                &name,
                &mc_version,
                java_major,
                &game_dir_input,
                &loader_type,
                &java_path,
                java_mode,
                &cancel_name,
            );
            match loader_type.as_str() {
                "fabric" => fabric::install_fabric_with_cancel_name(
                    &app_handle,
                    &name,
                    &cancel_name,
                    &mc_version,
                    &loader_version,
                    &game_dir,
                    &http,
                    use_mirror,
                    &mut loader_json,
                )?,
                "forge" => forge::install_forge_with_task_names(
                    &app_handle,
                    &name,
                    &name,
                    &cancel_name,
                    &mc_version,
                    &loader_version,
                    &game_dir,
                    &inst_dir,
                    &http,
                    selected_install_java_arch(&java_path, java_mode),
                    resolve_processor_java,
                    use_mirror,
                    &mut loader_json,
                    &client_status,
                )?,
                "quilt" => quilt::install_quilt_with_cancel_name(
                    &app_handle,
                    &name,
                    &cancel_name,
                    &mc_version,
                    &loader_version,
                    &game_dir,
                    &inst_dir,
                    &http,
                    use_mirror,
                    &mut loader_json,
                )?,
                "neoforge" => neoforge::install_neoforge_with_task_names(
                    &app_handle,
                    &name,
                    &name,
                    &cancel_name,
                    &mc_version,
                    &loader_version,
                    &game_dir,
                    &inst_dir,
                    &http,
                    resolve_processor_java,
                    use_mirror,
                    &mut loader_json,
                    &client_status,
                )?,
                _ => {}
            }
            Ok(loader_json)
        })();
        if let Err(error) = &result {
            let _ = crate::instance::abort_install_task(&cancel_name, error);
        }
        result
    });
    let handle = handle.map_err(|error| format!("创建 Loader 安装线程失败: {error}"))?;
    Ok(Some(LoaderInstallTask {
        handle: Some(handle),
        cancel_name: task_name,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JavaSelectionMode {
    Auto,
    Manual,
}

pub(crate) fn parse_java_selection_mode(value: Option<&str>) -> JavaSelectionMode {
    if value.is_some_and(|value| value.trim().eq_ignore_ascii_case("manual")) {
        JavaSelectionMode::Manual
    } else {
        JavaSelectionMode::Auto
    }
}

pub(crate) fn selected_install_java_arch(path: &str, mode: JavaSelectionMode) -> Option<&'static str> {
    // 自动选择阶段未确认启动 JVM；首启会按实际选择补齐架构依赖。
    if mode != JavaSelectionMode::Manual || path.is_empty() {
        return None;
    }
    crate::java_detect::java_executable_architecture(std::path::Path::new(path))
}

fn decide_selected_loader_java(
    loader_type: &str,
    java_path: &str,
    required_major: u32,
    path_matches: bool,
    mode: JavaSelectionMode,
) -> Result<Option<String>, String> {
    if java_path.is_empty() {
        return if mode == JavaSelectionMode::Auto {
            Ok(None)
        } else {
            Err(format!(
                "安装 {} 使用手动 Java 模式，但尚未选择 Java，请选择 Java {} 的 java.exe",
                loader_type, required_major
            ))
        };
    }
    if path_matches {
        return Ok(Some(java_path.to_string()));
    }
    if mode == JavaSelectionMode::Auto {
        return Ok(None);
    }
    Err(format!(
        "安装 {} 需要 Java {}，当前选择的 Java 无效或版本不匹配，请选择 Java {} 的 java.exe",
        loader_type, required_major, required_major
    ))
}

pub(crate) fn resolve_loader_java_for_install(
    app_handle: &tauri::AppHandle,
    name: &str,
    mc_version: &str,
    java_major: Option<u32>,
    game_dir_input: &str,
    loader_type: &str,
    java_path: &str,
    java_mode: JavaSelectionMode,
    cancel_name: &str,
) -> Result<String, String> {
    let selected_java = java_path.trim();
    if crate::instance::is_cancelled(cancel_name) {
        return Err("已取消".to_string());
    }
    let required_major = java_major
        .filter(|major| *major > 0)
        .unwrap_or_else(|| crate::modpack::get_required_java_major_pub(mc_version));
    // 自动模式的历史缓存可能来自旧版全盘扫描，只有用户明确选定的手动路径可直接探测。
    let selected_java = if java_mode == JavaSelectionMode::Manual {
        selected_java
    } else {
        ""
    };
    let path_matches = !selected_java.is_empty()
        && crate::java_detect::java_path_matches_requirements_cancelable(
            std::path::Path::new(selected_java),
            required_major,
            java_mode == JavaSelectionMode::Auto,
            cancel_name,
        )?;
    if let Some(java_path) = decide_selected_loader_java(
        loader_type,
        selected_java,
        required_major,
        path_matches,
        java_mode,
    )? {
        return Ok(java_path);
    }

    let emit = make_emitter(app_handle, name, cancel_name);
    if let Some(java) = crate::java_detect::find_automatic_java_blocking(
        Some(game_dir_input),
        required_major,
        cancel_name,
    )? {
        return Ok(java.path);
    }
    if required_major == 7 {
        return Err(format!(
            "安装 {} 需要 Java 7，请先手动安装 Java 7，或在设置里选择 Java 7 的 java.exe",
            loader_type
        ));
    }
    emit(
        "java",
        0,
        1,
        &format!("自动下载 Java {}...", required_major),
    );
    crate::java_download::download_java_sync_cancelable(
        required_major,
        game_dir_input,
        Some(cancel_name),
    )
    .map_err(|e| {
        format!(
            "安装 {} 需要 Java {}，自动下载失败: {}",
            loader_type, required_major, e
        )
    })
}

fn do_create_instance(
    app_handle: &tauri::AppHandle,
    name: &str,
    mc_version: &str,
    game_dir_input: &str,
    loader_type: &str,
    loader_version: &str,
    java_path: &str,
    java_mode: JavaSelectionMode,
    use_mirror: bool,
    cancel_name: &str,
) -> Result<String, InstanceInstallFailure> {
    let name = safe_path_name(name, "版本名")?;
    let name = name.as_str();
    let game_dir = resolve_game_dir(game_dir_input);
    if crate::instance::is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string().into());
    }

    crate::downloader::fs::ensure_managed_path_safe(&version_dir(&game_dir, name))?;
    let instance_lock = crate::mod_manager::mod_mutation_lock(game_dir_input, name)?;
    // 安装从创建标记一直持锁到提交或回滚，和删除、恢复使用同一个实例身份。
    let _instance_guard = instance_lock.try_lock().map_err(|error| match error {
        crate::transaction_lock::LockError::Busy => {
            "当前实例正在执行其他文件任务，请稍后重试".to_string()
        }
        crate::transaction_lock::LockError::Failed(message) => message,
    })?;
    let install_directory =
        InstanceInstallDirectory::create(&game_dir, name, mc_version, Some(cancel_name))?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        install_instance_files(
            app_handle,
            name,
            mc_version,
            game_dir_input,
            &game_dir,
            &install_directory,
            loader_type,
            loader_version,
            java_path,
            java_mode,
            use_mirror,
            cancel_name,
        )
    }))
    .unwrap_or_else(|_| Err("版本安装阶段异常退出".to_string()));
    install_directory.finish(result)
}

fn install_instance_files(
    app_handle: &tauri::AppHandle,
    name: &str,
    mc_version: &str,
    game_dir_input: &str,
    game_dir: &std::path::Path,
    install_directory: &InstanceInstallDirectory,
    loader_type: &str,
    loader_version: &str,
    java_path: &str,
    java_mode: JavaSelectionMode,
    use_mirror: bool,
    cancel_name: &str,
) -> Result<String, String> {
    let emit = make_emitter(app_handle, name, cancel_name);
    let inst_dir = &install_directory.path;

    let http = reqwest::blocking::Client::builder()
        .pool_max_idle_per_host(64)
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(DOWNLOAD_TOTAL_TIMEOUT_SECS))
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| e.to_string())?;

    let version_metadata = vanilla::fetch_vanilla_install_metadata(
        app_handle,
        name,
        cancel_name,
        mc_version,
        use_mirror,
    )?;
    let (client_ready, client_status) = std::sync::mpsc::channel();
    let loader_handle = spawn_loader_install(
        app_handle,
        name,
        mc_version,
        crate::instance::version_java_major(&version_metadata),
        game_dir_input,
        loader_type,
        loader_version,
        java_path,
        java_mode,
        game_dir,
        inst_dir,
        &http,
        use_mirror,
        cancel_name,
        client_status,
    )?;

    let vanilla_result = vanilla::install_vanilla_with_task_names(
        app_handle,
        name,
        name,
        cancel_name,
        mc_version,
        version_metadata,
        game_dir,
        inst_dir,
        &http,
        use_mirror,
        false,
        selected_install_java_arch(java_path, java_mode),
        client_ready,
    );
    let mut ver_json = match vanilla_result {
        Ok(ver_json) => ver_json,
        Err(vanilla_error) => {
            let _ = crate::instance::abort_install_task(cancel_name, &vanilla_error);
            if let Some(task) = loader_handle {
                let _ = join_loader_install(task);
            }
            return Err(crate::instance::install_stop_error(
                cancel_name,
                vanilla_error,
            ));
        }
    };

    if let Some(task) = loader_handle {
        let loader_json = join_loader_install(task)
            .map_err(|error| crate::instance::install_stop_error(cancel_name, error))?;
        merge_loader_install_result(&mut ver_json, &loader_json)?;
    }
    if loader_type == "fabric" {
        // 快照版 API 的版本范围校验依赖客户端 JAR 内的版本信息。
        fabric::install_fabric_api(
            app_handle,
            name,
            cancel_name,
            mc_version,
            loader_version,
            inst_dir,
            use_mirror,
        )?;
    }
    crate::instance::set_minecraft_language(inst_dir, "zh_cn")?;
    strip_launcher_private_version_fields(&mut ver_json);

    vanilla::validate_installed_client(
        &crate::instance::version_jar_path(inst_dir, name),
        &ver_json,
        Some(cancel_name),
    )?;
    // 取消与最终发布共用任务状态，已接受取消的实例不能再写入最终版本。
    crate::instance::begin_install_commit(cancel_name)?;
    emit("committing", 0, 1, "正在保存版本配置...");
    crate::instance::commit_instance_install_version(inst_dir, name, &ver_json)?;

    remove_install_marker(&install_directory.marker_path)
        .map_err(|error| format!("安装已完成，但{}", error))?;
    Ok(format!("版本 {} 创建成功", name))
}

#[cfg(test)]

mod tests {
    #[cfg(windows)]
    #[test]
    fn windows_处理器可用实际_java_执行超过系统命令上限的类路径() {
        let Some(java) = std::env::var_os("PATH").as_ref().and_then(|paths| {
            std::env::split_paths(paths).map(|dir| dir.join("java.exe")).find(|path| path.is_file())
        }) else { return };
        let fixture = crate::windows_paths::test_support::LongPathDirectory::with_minimum_length("processor-long-classpath", 0);
        let entry = fixture.path.join("processor-dependency.jar");
        let entries = vec![entry.as_path(); 1024];
        let classpath = std::env::join_paths(entries).unwrap();
        assert!(classpath.len() > 32_767);
        super::run_java_process_cancelable(java.to_str().unwrap(), classpath.to_str().unwrap(),
            "-version", &[], &fixture.path, "processor-long-command-test").unwrap();
        assert_eq!(std::fs::read_dir(&fixture.path).unwrap().count(), 0);
        eprintln!("已验证 Java 处理器长类路径与临时文件回收");
    }

    #[test]
    fn 同一依赖只使用声明同一摘要的下载源() {
        let task = |url: &str, path: &str, hash: Option<String>, size| {
            (url.to_string(), std::path::PathBuf::from(path), hash, size)
        };
        let sha1 = "a".repeat(40);
        let grouped = super::dedupe_loader_download_tasks(vec![
            task("https://first.invalid/a.jar", "library.jar", None, None),
            task("", "library.jar", Some(sha1.clone()), Some(32)),
            task("https://second.invalid/a.jar", "./library.jar", Some(sha1.to_ascii_uppercase()), None),
            task("https://third.invalid/a.jar", "library.jar", Some(sha1.clone()), Some(32)),
        ]).unwrap();
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].0, ["https://second.invalid/a.jar", "https://third.invalid/a.jar"]);
        assert_eq!(grouped[0].2.as_deref(), Some(sha1.as_str()));
        assert_eq!(grouped[0].3, Some(32));

        for (hash, size, field) in [("b".repeat(40), 32, "SHA-1"), (sha1.clone(), 64, "大小")] {
            let error = super::dedupe_loader_download_tasks(vec![
                task("https://first.invalid/a.jar", "library.jar", Some(sha1.clone()), Some(32)),
                task("https://second.invalid/a.jar", "./library.jar", Some(hash), Some(size)),
            ]).unwrap_err();
            assert!(error.contains(field), "{error}");
        }
    }

    #[test]
    fn 未知长度的官方依赖仍有真实写入上限() {
        let url = "https://downloads.invalid/library.jar";
        let target = std::path::Path::new("library.jar");
        let fallback = super::MAX_INSTALL_FILE_WITHOUT_SIZE;
        let request = super::loader_download_request(url, target, None, None, false);
        assert!(request.check_size_limit(fallback).is_ok());
        assert!(request.check_size_limit(fallback + 1).is_err());
        let larger = fallback * 2;
        let request = super::loader_download_request(url, target, None, Some(larger), false);
        assert!(request.check_size_limit(larger).is_ok());
        assert!(request.check_size_limit(larger + 1).is_err());
    }

    #[test]
    fn 已发布的客户端丢失或下载线程退出时处理器立即失败() {
        let root = install_test_root("missing-processor-client");
        let jar = root.join("client.jar");
        let cancel_name = "missing-processor-client";
        let (client_ready, client_status) = std::sync::mpsc::channel();
        client_ready.send(Ok(())).unwrap();
        let error =
            super::wait_for_installed_client(&jar, cancel_name, &client_status).unwrap_err();
        assert!(error.contains("无法读取"), "{error}");
        drop(client_ready);
        let error =
            super::wait_for_installed_client(&jar, cancel_name, &client_status).unwrap_err();
        assert!(error.contains("安装线程退出"), "{error}");
    }

    #[test]
    fn 安装归档按最短冷却时间重试并继续同一下载任务() {
        use super::{try_archive_candidates_with_wait, ArchiveCandidateError, DownloadCandidate, DownloadRequest};
        use crate::downloader::manager::DeferredDownload;
        use std::time::Duration;
        let mut attempts = Vec::new();
        let candidates = [
            "https://mirror.invalid/installer",
            "https://official.invalid/installer",
        ].into_iter().map(DownloadCandidate::new).collect();
        let result = try_archive_candidates_with_wait(
            candidates, None, || {},
            |candidate, retry, alternate| {
                let mirror = candidate.url.contains("mirror.invalid");
                attempts.push((mirror, retry.is_some(), alternate));
                if let Some(request) = retry {
                    assert_eq!(request.id, "initial-official");
                    return Ok(candidate.url);
                }
                let (id, wait) = if mirror {
                    ("initial-mirror", Duration::from_secs(30))
                } else {
                    ("initial-official", Duration::from_millis(5))
                };
                let request = DownloadRequest::new(id, vec![candidate], "unused.jar");
                Err(ArchiveCandidateError::Deferred(DeferredDownload {
                    request: Box::new(request),
                    wait,
                    reason: "限流".to_string(),
                }))
            },
        );
        assert_eq!(result.unwrap(), "https://official.invalid/installer");
        assert_eq!(attempts, [(true, false, true), (false, false, true), (false, true, true)]);
    }

    #[test]
    fn 进度标识区分同名任务并保留重试的新登记() {
        let key_a = format!("progress-a-{:032x}", rand::random::<u128>());
        let key_b = format!("progress-b-{:032x}", rand::random::<u128>());
        let first = super::ProgressRegistration::new(&key_a, Some("first".to_string()));
        let other = super::ProgressRegistration::new(&key_b, Some("other-directory".to_string()));
        let captured_first = super::progress_task_id(&key_a);
        assert_eq!(super::progress_task_id(&key_b), "other-directory");
        let retry = super::ProgressRegistration::new(&key_a, Some("retry".to_string()));
        drop(first);
        assert_eq!(captured_first, "first");
        assert_eq!(super::progress_task_id(&key_a), "retry");
        assert_eq!(super::progress_task_id(&key_b), "other-directory");
        drop(retry);
        drop(other);
        assert!(super::progress_task_id(&key_a).is_empty());
        assert!(super::progress_task_id(&key_b).is_empty());
    }

    #[test]
    fn 无校验信息时残留非空文件不能视为已完成() {
        let path =
            std::env::temp_dir().join(format!("oaoi-installer-existing-{}", std::process::id()));
        std::fs::write(&path, b"partial").unwrap();
        assert!(!super::existing_file_ok(&path, None, None));
        assert!(super::existing_file_ok(&path, None, Some(7)));
        let _ = std::fs::remove_file(path);
    }

    use super::{
        build_data_map, decide_selected_loader_java, library_merge_key, parse_java_selection_mode,
        resolve_data_arg, verify_processor_outputs, InstanceInstallDirectory, JavaSelectionMode,
    };

    fn install_test_root(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "oaoi-install-{}-{:032x}",
            label,
            rand::random::<u128>()
        ))
    }

    fn remove_install_test_root(root: &std::path::Path) {
        let resolved = root.canonicalize().unwrap();
        let temp = std::env::temp_dir().canonicalize().unwrap();
        assert_eq!(resolved.parent(), Some(temp.as_path()));
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[test]
    fn 加载器暂存与同名客户端各自保留() {
        let root = install_test_root("loader-staging");
        for name in ["Forge-Installer", "NeoForge-Installer"] {
            let instance = root.join(name);
            std::fs::create_dir_all(&instance).unwrap();
            let client = crate::instance::version_jar_path(&instance, name);
            std::fs::write(&client, b"client").unwrap();
            let staging = super::LoaderInstallerStaging::create(&instance).unwrap();
            let directory = staging.directory.clone();
            std::fs::write(directory.join("installer.jar"), b"installer").unwrap();
            drop(staging);
            assert_eq!(std::fs::read(&client).unwrap(), b"client");
            assert!(!directory.exists());
        }
        remove_install_test_root(&root);
    }

    #[test]
    fn 官方_profile_带引号哈希能校验实际输出且拒绝坏哈希() {
        let root = install_test_root("processor-literal-sha1");
        let libs = root.join("libraries");
        let temp = root.join("installer");
        std::fs::create_dir_all(&temp).unwrap();
        let output = temp.join("client.jar");
        let content = b"processor-generated-client";
        std::fs::write(&output, content).unwrap();
        let sha1 = sha1_smol::Sha1::from(content.as_slice())
            .digest()
            .to_string();
        let mut profile = serde_json::json!({
            "data": {
                "MC_SLIM": {"client": "/client.jar", "server": "/server.jar"},
                "MC_SLIM_SHA": {"client": format!("'{}'", sha1), "server": "'unused'"}
            }
        });
        let processor = serde_json::json!({"outputs": {"{MC_SLIM}": "{MC_SLIM_SHA}"}});
        let build_map = |profile: &serde_json::Value| {
            build_data_map(
                profile,
                &libs,
                &output,
                &root.join("installer.jar"),
                &temp,
                "1.20.1",
            )
        };
        let data = build_map(&profile);
        assert_eq!(data["MC_SLIM_SHA"], sha1);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        verify_processor_outputs(&processor, &data, &libs, &temp, "NeoForge", &cancel).unwrap();
        let direct = serde_json::json!({"outputs": {"'client.jar'": format!("'{}'", sha1)}});
        verify_processor_outputs(&direct, &data, &libs, &temp, "Forge", &cancel).unwrap();
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            verify_processor_outputs(&direct, &data, &libs, &temp, "Forge", &cancel),
            Err("用户取消安装".to_string())
        );
        cancel.store(false, std::sync::atomic::Ordering::Relaxed);

        for invalid in [
            format!("'{}", sha1),
            format!("{}'", sha1),
            format!("''{}''", sha1),
            format!("'{}'", "g".repeat(40)),
            format!("'{}'", "0".repeat(40)),
            "'abc'".to_string(),
        ] {
            profile["data"]["MC_SLIM_SHA"]["client"] = invalid.into();
            let result = verify_processor_outputs(
                &processor,
                &build_map(&profile),
                &libs,
                &temp,
                "NeoForge",
                &cancel,
            );
            assert!(result.is_err());
        }
        std::fs::write(&output, b"tampered-client").unwrap();
        assert!(
            verify_processor_outputs(&processor, &data, &libs, &temp, "NeoForge", &cancel).is_err()
        );
        remove_install_test_root(&root);
    }

    #[test]
    fn profile_字面量不会被再次解释为变量或路径() {
        let root = install_test_root("processor-literal-paths");
        let libs = root.join("libraries");
        let temp = root.join("installer");
        let profile = serde_json::json!({
            "data": {
                "MAVEN": {"client": "[example:artifact:1.0:client]"},
                "ARCHIVE": {"client": "/data/client.lzma"},
                "LITERAL_MAVEN": {"client": "'[example:artifact:1.0:client]'"},
                "LITERAL_ARCHIVE": {"client": "'/data/client.lzma'"},
                "LITERAL_VARIABLE": {"client": "'{SIDE}'"},
                "DIRECT_LITERAL": "'文字'"
            }
        });
        let data = build_data_map(
            &profile,
            &libs,
            &root.join("client.jar"),
            &root.join("installer.jar"),
            &temp,
            "1.20.1",
        );
        assert_eq!(
            std::path::Path::new(&data["MAVEN"]),
            libs.join("example/artifact/1.0/artifact-1.0-client.jar")
        );
        assert_eq!(
            std::path::Path::new(&data["ARCHIVE"]),
            temp.join("data/client.lzma")
        );
        for (key, value) in [
            ("LITERAL_MAVEN", "[example:artifact:1.0:client]"),
            ("LITERAL_ARCHIVE", "/data/client.lzma"),
            ("LITERAL_VARIABLE", "{SIDE}"),
            ("DIRECT_LITERAL", "文字"),
        ] {
            assert_eq!(
                resolve_data_arg(&format!("{{{}}}", key), &data, &libs),
                value
            );
            assert_eq!(
                resolve_data_arg(&format!("'{}'", value), &data, &libs),
                value
            );
        }
        assert_eq!(
            resolve_data_arg("[example:artifact:1.0:client]", &data, &libs),
            data["MAVEN"]
        );
    }

    #[test]
    fn 重复创建失败不会清理正在安装的目录() {
        let root = install_test_root("duplicate");
        let owner = InstanceInstallDirectory::create(&root, "Test", "1.20.1", None).unwrap();
        let partial = owner.path.join("正在下载.jar");
        std::fs::write(&partial, b"partial").unwrap();
        assert!(InstanceInstallDirectory::create(&root, "Test", "1.20.1", None).is_err());
        assert!(InstanceInstallDirectory::create(&root, "Test.", "1.20.1", None).is_err());
        #[cfg(windows)]
        assert!(InstanceInstallDirectory::create(&root, "test", "1.20.1", None).is_err());
        assert_eq!(std::fs::read(&partial).unwrap(), b"partial");
        let path = owner.path.clone();
        drop(owner);
        assert!(!path.exists());
        remove_install_test_root(&root);
    }

    #[cfg(windows)]
    #[test]
    fn 清理遇到被占用文件时保留可恢复的标记() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = install_test_root("locked-cleanup");
        let owner = InstanceInstallDirectory::create(&root, "Locked", "1.20.1", None).unwrap();
        let partial = owner.path.join("下载中.jar");
        std::fs::write(&partial, b"partial").unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&partial)
            .unwrap();
        let path = owner.path.clone();
        let marker = owner.marker_path.clone();
        let marker_contents = owner.marker_contents.clone();
        let failure = owner.finish(Err("用户取消安装".to_string())).unwrap_err();
        let (stage, detail, retained_path) = failure.terminal_event(true);
        assert_eq!(stage, "error");
        assert!(detail.contains("用户取消安装"));
        assert_eq!(retained_path.as_deref(), path.to_str());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), marker_contents);
        drop(lock);
        super::cleanup_unfinished_instance_directory(&path, &marker_contents).unwrap();
        assert!(!path.exists());
        remove_install_test_root(&root);
    }

    #[test]
    fn 普通安装取消且成功清理时仍显示已取消() {
        let root = install_test_root("cancelled-cleanup");
        let owner = InstanceInstallDirectory::create(&root, "Cancelled", "1.20.1", None).unwrap();
        let path = owner.path.clone();
        let result = owner.finish(Err("用户取消安装".to_string())).unwrap_err();
        assert_eq!(
            result.terminal_event(true),
            ("cancelled", "用户取消安装".to_string(), None)
        );
        assert!(!path.exists());
        remove_install_test_root(&root);
    }

    #[test]
    fn 安装结束保留完整实例且不清理其他事务标记() {
        let root = install_test_root("ownership");
        let complete = InstanceInstallDirectory::create(&root, "Complete", "1.20.1", None).unwrap();
        std::fs::write(
            &complete.final_json,
            br#"{"mainClass":"net.minecraft.client.main.Main"}"#,
        )
        .unwrap();
        let final_json = complete.final_json.clone();
        drop(complete);
        assert!(final_json.is_file());

        let replaced = InstanceInstallDirectory::create(&root, "Replaced", "1.20.1", None).unwrap();
        std::fs::write(&replaced.marker_path, "transaction=another-install\n").unwrap();
        let replaced_path = replaced.path.clone();
        drop(replaced);
        assert!(replaced_path.is_dir());
        remove_install_test_root(&root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_java分号路径在创建实例目录前被拒绝() {
        let root = install_test_root("classpath");
        for (game_dir, name) in [
            (root.join("含;分号"), "正常版本"),
            (root.clone(), "含;分号版本"),
        ] {
            let error = match InstanceInstallDirectory::create(&game_dir, name, "1.20.1", None) {
                Ok(_) => panic!("Java 无法加载的路径不应创建实例"),
                Err(error) => error,
            };
            assert!(error.contains("英文分号"), "{error}");
            assert!(!root.exists(), "拒绝后不应留下版本父目录或安装标记");
        }
    }

    #[cfg(windows)]
    #[test]
    fn 版本父目录联接在创建实例前被拒绝() {
        use std::os::windows::process::CommandExt;

        let root = install_test_root("versions-junction");
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let versions = root.join("versions");
        let output = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&versions)
            .arg(&outside)
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let result = InstanceInstallDirectory::create(&root, "禁止重定向", "1.20.1", None);
        assert!(matches!(result, Err(error) if error.contains("重解析点")));
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        std::fs::remove_dir(&versions).unwrap();
        remove_install_test_root(&root);
    }

    #[test]
    fn 安装器归档写入前拒绝文件与目录冲突() {
        use super::{extract_installer_archive, ArchiveCandidateError};
        use std::io::Write;

        let root = install_test_root("archive-type-conflict");
        let staged = root.join("staged");
        std::fs::create_dir_all(&staged).unwrap();
        let mut cases = vec![
            ["maven/cache", "maven/cache/version.json"],
            ["maven/cache/version.json", "maven/cache"],
        ];
        if cfg!(windows) {
            cases.push(["maven/Cache", "Maven/cache/version.json"]);
        }
        for (index, names) in cases.into_iter().enumerate() {
            let installer = root.join(format!("installer-{index}.jar"));
            let file = std::fs::File::create(&installer).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            for name in names {
                zip.start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(b"file").unwrap();
            }
            drop(zip.finish().unwrap());
            let mut file = crate::downloader::fs::open_stable_read(&installer).unwrap();
            let result = extract_installer_archive(&mut file, &staged, "Forge", "test");
            drop(file);
            assert!(matches!(result, Err(ArchiveCandidateError::Invalid(_))));
            assert!(std::fs::read_dir(&staged).unwrap().next().is_none());
        }
        remove_install_test_root(&root);
    }

    #[test]
    fn 正版安装错误仅在档案过期时提供刷新标识() {
        let expired = crate::auth::GAME_DOWNLOAD_ACCOUNT_EXPIRED_MESSAGE;
        let error = super::CreateInstanceError::from(expired.to_string());
        assert_eq!(
            serde_json::to_value(error).unwrap(),
            serde_json::json!({"kind":"game-download-account-expired","message":expired}),
        );
        let network_error = super::CreateInstanceError::from("正版档案查询失败".to_string());
        assert_eq!(
            serde_json::to_value(network_error).unwrap(),
            serde_json::json!("正版档案查询失败"),
        );
    }

    #[test]
    fn 安装器逐一核对实际加载器版本并兼容旧坐标() {
        use super::{validate_installer_loader_version, ArchiveCandidateError};

        for (name, mc, selected, actual, expected_coordinate) in [
            (
                "Forge",
                "1.7.10",
                "10.13.4.1614-1.7.10",
                "10.13.4.1558-1.7.10",
                "net.minecraftforge:forge:1.7.10-10.13.4.1614-1.7.10",
            ),
            (
                "Forge",
                "1.20.1",
                "47.4.0",
                "47.3.0",
                "net.minecraftforge:forge:1.20.1-47.4.0",
            ),
            (
                "NeoForge",
                "1.20.1",
                "47.1.106",
                "47.1.105",
                "net.neoforged:forge:1.20.1-47.1.106",
            ),
            (
                "NeoForge",
                "1.21.1",
                "21.1.100",
                "21.1.99",
                "net.neoforged:neoforge:21.1.100",
            ),
        ] {
            let version = serde_json::json!({"libraries":[{"name":expected_coordinate}]});
            assert!(validate_installer_loader_version(&version, None, name, mc, selected).is_ok());
            assert!(matches!(
                validate_installer_loader_version(&version, None, name, mc, actual),
                Err(ArchiveCandidateError::Invalid(_))
            ));
        }
        let legacy = serde_json::json!({"id":"1.7.10-Forge10.13.4.1614-1.7.10"});
        assert!(validate_installer_loader_version(
            &legacy,
            None,
            "Forge",
            "1.7.10",
            "10.13.4.1614-1.7.10",
        )
        .is_ok());
    }

    #[test]
    fn selected_java_is_accepted_when_major_matches() {
        let java = decide_selected_loader_java(
            "forge",
            r"E:\Java\jdk-17\bin\java.exe",
            17,
            true,
            JavaSelectionMode::Manual,
        )
        .unwrap()
        .unwrap();

        assert_eq!(java, r"E:\Java\jdk-17\bin\java.exe");
    }

    #[test]
    fn automatic_java_ignores_stale_mismatched_path() {
        let java = decide_selected_loader_java(
            "forge",
            r"E:\Java\jdk-17\bin\java.exe",
            21,
            false,
            JavaSelectionMode::Auto,
        )
        .unwrap();

        assert_eq!(java, None);
    }

    #[test]
    fn automatic_java_reuses_matching_path_without_scanning() {
        let java = decide_selected_loader_java(
            "neoforge",
            r"E:\Java\jdk-21\bin\java.exe",
            21,
            true,
            JavaSelectionMode::Auto,
        )
        .unwrap();

        assert_eq!(java.as_deref(), Some(r"E:\Java\jdk-21\bin\java.exe"));
    }

    #[test]
    fn manual_java_rejects_mismatched_path() {
        let error = decide_selected_loader_java(
            "neoforge",
            r"E:\Java\jdk-17\bin\java.exe",
            21,
            false,
            JavaSelectionMode::Manual,
        )
        .unwrap_err();

        assert!(error.contains("安装 neoforge 需要 Java 21"));
        assert!(error.contains("版本不匹配"));
    }

    #[test]
    fn manual_java_requires_selected_path() {
        let error = decide_selected_loader_java("forge", "", 17, false, JavaSelectionMode::Manual)
            .unwrap_err();

        assert!(error.contains("手动 Java 模式"));
        assert!(error.contains("尚未选择 Java"));
    }

    #[test]
    fn java_mode_request_defaults_to_auto_and_accepts_manual() {
        assert_eq!(parse_java_selection_mode(None), JavaSelectionMode::Auto);
        assert_eq!(parse_java_selection_mode(Some("")), JavaSelectionMode::Auto);
        assert_eq!(
            parse_java_selection_mode(Some("AUTO")),
            JavaSelectionMode::Auto
        );
        assert_eq!(
            parse_java_selection_mode(Some(" manual ")),
            JavaSelectionMode::Manual
        );
        assert_eq!(
            parse_java_selection_mode(Some("unknown")),
            JavaSelectionMode::Auto
        );
    }

    #[test]
    fn library_merge_key_matches_installer_classifier_semantics() {
        let key = library_merge_key;
        assert!(key("example:library:1.0").is_some());
        assert_eq!(
            key("example:library:1.0"),
            key("example:library:2.0@jar")
        );
        assert_eq!(
            key("example:library:1.0:natives-windows"),
            key("example:library:2.0:natives-windows@jar")
        );
        assert_ne!(key("example:library:1.0"), key("example:library:1.0@zip"));
        assert_ne!(
            key("example:library:1.0:natives-windows"),
            key("example:library:1.0:natives-linux")
        );
        assert_ne!(
            key("example:library:1.0:natives-windows"),
            key("example:library:1.0:natives-windows@zip")
        );
        assert_eq!(
            key("example:library:1.0@zip:natives-windows"),
            key("example:library:2.0:natives-windows@zip")
        );
        assert_eq!(
            super::maven_name_to_path("example.tools:library:1.0:natives-windows@zip"),
            "example/tools/library/1.0/library-1.0-natives-windows.zip"
        );
    }
}
