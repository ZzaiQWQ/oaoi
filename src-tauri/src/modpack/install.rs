use super::cf_download::cf_cdn_urls;
use super::download_mirror::{append_unique_urls, ordered_mod_download_urls};
use super::{
    build_http_client, detect_target_dir, emit_progress, ensure_archive_path_is_not_launcher_state,
    ModpackKind, ModpackMeta, CF_UNCLASSIFIED_DIR, MAX_MODPACK_ENTRY_SIZE,
    MAX_MODPACK_MANIFEST_FILES, MAX_MODPACK_TOTAL_SIZE, MAX_MODPACK_URL_LENGTH,
};
use crate::downloader::event::{DownloadEvent, DownloadOutcome};
use crate::downloader::request::{is_modpack_download_url, DownloadByteBudget};
use crate::downloader::{
    DownloadCandidate, DownloadEngineOptions, DownloadManager, DownloadRequest,
};
use crate::installer::{
    empty_loader_json, fetch_json_request_cancelable, merge_loader_install_result,
};
use crate::instance::{
    cf_api_key, install_download_pool, register_download_manager, safe_join, safe_path_name,
    strip_launcher_private_version_fields,
};
use crate::modpack_sources::{
    curseforge_source_relative_path, sha1_from_curseforge_hashes, CurseForgeFileSource,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
struct ModpackDownloadTask {
    urls: Vec<String>,
    dest: std::path::PathBuf,
    sha1: Option<String>,
    sha512: Option<String>,
    expected_size: Option<u64>,
    restrict_modpack_sources: bool,
    curseforge_source: Option<CurseForgeFileSource>,
}

struct CategoryCounter {
    done: AtomicUsize,
    total: usize,
}

#[derive(Debug, Clone)]
struct ModpackDownloadError {
    failed_count: usize,
    total_files: usize,
    message: String,
    cancelled: bool,
}

impl ModpackDownloadError {
    fn new(failed_count: usize, total_files: usize, message: impl Into<String>) -> Self {
        Self {
            failed_count,
            total_files,
            message: message.into(),
            cancelled: false,
        }
    }

    fn cancelled(total_files: usize, message: impl Into<String>) -> Self {
        Self {
            failed_count: 0,
            total_files,
            message: message.into(),
            cancelled: true,
        }
    }
}

const MODPACK_DOWNLOAD_WORKERS: usize = 48;
const MODPACK_FILE_RETRY_DELAY_SECS: u64 = 15;
const MODPACK_FILE_STALL_TIMEOUT_SECS: u64 = 10;
const MODPACK_FILE_SLOW_SAMPLE_SECS: u64 = 10;
const MODPACK_FILE_SLOW_MIN_BYTES_PER_SEC: u64 = 32 * 1024;
const CF_API_COOLDOWN_SECS: u64 = 15;
const CF_API_RETRY_ATTEMPTS: usize = 2;
const CF_FALLBACK_CONCURRENCY: usize = 4;
const CF_OFFICIAL_API_BASE: &str = "https://api.curseforge.com";
const CF_MIRROR_API_BASE: &str = "https://mod.mcimirror.top/curseforge";
const CF_FILE_IDENTITY_MISMATCH: &str = "CurseForge 文件不属于清单指定的项目或版本";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct UnresolvedCurseForgeFile {
    project_id: u32,
    file_id: u32,
    try_individual_api: bool,
}

#[derive(Default)]
struct CurseForgeApiThrottle {
    cooldown_until: Mutex<HashMap<String, Instant>>,
}

impl CurseForgeApiThrottle {
    fn remaining(&self, url: &str) -> Option<Duration> {
        let source = curseforge_api_source(url);
        let mut cooldown = self
            .cooldown_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        match cooldown.get(&source).copied() {
            Some(until) if until > now => Some(until.duration_since(now)),
            Some(_) => {
                cooldown.remove(&source);
                None
            }
            None => None,
        }
    }

    fn wait_until_ready(&self, cancel_name: &str, url: &str) -> Result<(), String> {
        loop {
            ensure_modpack_not_cancelled(cancel_name)?;
            let Some(remaining) = self.remaining(url) else {
                return Ok(());
            };
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        }
    }

    fn record_failure(&self, url: &str, error: &str) {
        if !curseforge_api_requires_cooldown(error) {
            return;
        }
        let source = curseforge_api_source(url);
        let until = Instant::now() + Duration::from_secs(CF_API_COOLDOWN_SECS);
        let mut cooldown = self
            .cooldown_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cooldown.get(&source).is_none_or(|current| *current < until) {
            cooldown.insert(source, until);
        }
    }
}

fn curseforge_api_source(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| url.to_string())
}

fn parse_curseforge_http_status(error: &str) -> Option<u16> {
    let lower = error.to_ascii_lowercase();
    if let Some(status_index) = lower.find("http status") {
        let status_text = &lower[status_index + "http status".len()..];
        if let Some(open_index) = status_text.find('(') {
            let digits = status_text[open_index + 1..]
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect::<String>();
            if let Ok(status) = digits.parse::<u16>() {
                return (100..=599).contains(&status).then_some(status);
            }
        }
    }

    let tokens = lower.split_whitespace().collect::<Vec<_>>();
    for pair in tokens.windows(2) {
        if pair[0].trim_matches(|character: char| !character.is_ascii_alphabetic()) != "http" {
            continue;
        }
        let digits = pair[1]
            .trim_matches(|character: char| !character.is_ascii_digit())
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect::<String>();
        if let Ok(status) = digits.parse::<u16>() {
            if (100..=599).contains(&status) {
                return Some(status);
            }
        }
    }
    None
}

fn curseforge_api_requires_cooldown(error: &str) -> bool {
    matches!(
        parse_curseforge_http_status(error),
        Some(429 | 500 | 502 | 503 | 504)
    )
}

fn curseforge_api_urls(path: &str, use_mirror: bool) -> [String; 2] {
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let official = format!("{CF_OFFICIAL_API_BASE}{path}");
    let mirror = format!("{CF_MIRROR_API_BASE}{path}");
    if use_mirror {
        [mirror, official]
    } else {
        [official, mirror]
    }
}

fn split_curseforge_api_urls_by_cooldown(
    urls: &[String],
    throttle: &CurseForgeApiThrottle,
) -> (Vec<String>, Vec<(String, Duration)>) {
    let mut ready = Vec::new();
    let mut cooling = Vec::new();
    for url in urls {
        if let Some(remaining) = throttle.remaining(url) {
            cooling.push((url.clone(), remaining));
        } else {
            ready.push(url.clone());
        }
    }
    (ready, cooling)
}

fn classify_modpack_path(inst_dir: &Path, dest: &Path) -> &'static str {
    let Some(directory) = dest
        .strip_prefix(inst_dir)
        .ok()
        .and_then(Path::parent)
        .and_then(|parent| parent.iter().next())
        .and_then(|part| part.to_str())
    else {
        return "other";
    };
    match directory.to_ascii_lowercase().as_str() {
        "mods" => "mods",
        "resourcepacks" | "resources" => "resourcepacks",
        "shaderpacks" | "shaders" => "shaderpacks",
        "config" => "config",
        _ => "other",
    }
}

#[derive(Clone)]
struct ModpackTaskInfo {
    category: String,
    first_url: String,
}

fn modpack_download_options() -> DownloadEngineOptions {
    let mut options = DownloadEngineOptions::default();
    options.max_global_connections = DownloadEngineOptions::default_global_connection_limit();
    options.max_connections_per_file = options.max_global_connections;
    options.max_active_files = MODPACK_DOWNLOAD_WORKERS;
    options.candidate_no_progress_timeout = Duration::from_secs(MODPACK_FILE_STALL_TIMEOUT_SECS);
    options.candidate_low_speed_limit = MODPACK_FILE_SLOW_MIN_BYTES_PER_SEC;
    options.candidate_low_speed_window = Duration::from_secs(MODPACK_FILE_SLOW_SAMPLE_SECS);
    options.candidate_retry_delay = Duration::from_secs(MODPACK_FILE_RETRY_DELAY_SECS);
    options.source_cooldown_duration = Duration::from_secs(MODPACK_FILE_RETRY_DELAY_SECS);
    options.read_timeout = Duration::from_secs(MODPACK_FILE_STALL_TIMEOUT_SECS);
    options
}

fn build_download_request(index: usize, task: &ModpackDownloadTask) -> DownloadRequest {
    let candidates = task
        .urls
        .iter()
        .cloned()
        .map(DownloadCandidate::new)
        .collect::<Vec<_>>();
    let mut request = DownloadRequest::new(format!("modpack-file-{index}"), candidates, &task.dest)
        .with_max_size(MAX_MODPACK_ENTRY_SIZE);
    if let Some(sha1) = task.sha1.as_deref().filter(|sha1| !sha1.trim().is_empty()) {
        request = request.with_expected_sha1(sha1.trim().to_string());
    }
    if let Some(sha512) = task.sha512.as_deref() {
        request = request.with_expected_sha512(sha512.to_string());
    }
    if let Some(size) = task.expected_size {
        request = request.with_expected_size(size);
    }
    if task.sha1.is_none() && task.sha512.is_none() {
        request = request.with_platform_cdn_only();
    } else if task.restrict_modpack_sources {
        request = request.with_modpack_download_sources();
    }
    request
}

fn modpack_payload_path(inst_dir: &Path, relative: &str) -> Result<PathBuf, String> {
    ensure_archive_path_is_not_launcher_state(relative)?;
    let destination = safe_join(inst_dir, relative)?;
    let root_component = destination
        .strip_prefix(inst_dir)
        .ok()
        .and_then(|path| path.iter().next())
        .and_then(|part| part.to_str())
        .ok_or("整合包路径缺少有效的根文件名")?;
    let instance_name = inst_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("整合包名称无效")?;
    let client_path = crate::instance::version_jar_path(inst_dir, instance_name);
    let launcher_files = crate::downloader::fs::managed_paths(&client_path);
    #[cfg(windows)]
    let normalized_root = crate::instance::windows_ordinal_case_key(root_component);
    let matches_launcher_file = launcher_files
        .iter()
        .filter_map(|path| path.file_name()?.to_str())
        .any(|file_name| {
            #[cfg(windows)]
            {
                crate::instance::windows_ordinal_case_key(file_name) == normalized_root
            }
            #[cfg(not(windows))]
            {
                file_name == root_component
            }
        });
    if matches_launcher_file {
        return Err(format!(
            "整合包不能覆盖游戏客户端或下载状态文件: {}",
            relative
        ));
    }
    #[cfg(windows)]
    if let Some((stem, extension)) = root_component.rsplit_once('.') {
        if stem.encode_utf16().count() <= 8 && extension.len() <= 3 {
            let potential_short_name = launcher_files
                .iter()
                .filter_map(|path| path.extension()?.to_str())
                .any(|ext| {
                    ext.get(..ext.len().min(3))
                        .is_some_and(|short| short.eq_ignore_ascii_case(extension))
                });
            if potential_short_name {
                let root_path = inst_dir.join(root_component);
                match root_path.canonicalize() {
                    Ok(actual)
                        if launcher_files.iter().any(|path| {
                            path.canonicalize().is_ok_and(|reserved| actual == reserved)
                        }) =>
                    {
                        return Err(format!(
                            "整合包不能通过 Windows 路径别名覆盖游戏客户端: {}",
                            relative
                        ));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // 下载阶段会分配新的 NTFS 短名，拒绝尚未指向文件的自动短名模式。
                        if stem.rsplit_once('~').is_some_and(|(_, suffix)| {
                            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                        }) {
                            return Err(format!(
                                "整合包不能使用可能与游戏客户端重合的 Windows 短文件名: {}",
                                relative
                            ));
                        }
                    }
                    Err(error) => {
                        return Err(format!("检查整合包目标路径失败 {}: {}", relative, error))
                    }
                }
            }
        }
    }
    Ok(destination)
}

fn modrinth_download_tasks(
    files: &[super::MrpackFile],
    inst_dir: &Path,
    use_mirror: bool,
) -> Result<Vec<ModpackDownloadTask>, String> {
    files
        .iter()
        .map(|file| {
            // 摘要校验内容，下载地址和每次跳转独立验证来源。
            let urls = ordered_mod_download_urls(
                file.urls.iter().cloned().filter(|value| {
                    reqwest::Url::parse(value.trim()).is_ok_and(|url| is_modpack_download_url(&url))
                }),
                use_mirror,
                true,
            );
            if urls.is_empty() {
                return Err(format!("整合包文件缺少受支持的 HTTPS 下载来源: {}", file.path));
            }
            Ok(ModpackDownloadTask {
                urls,
                dest: modpack_payload_path(inst_dir, &file.path)?,
                sha1: Some(file.sha1.clone()),
                sha512: Some(file.sha512.clone()),
                expected_size: Some(file.file_size),
                restrict_modpack_sources: true,
                curseforge_source: None,
            })
        })
        .collect()
}

fn validate_modpack_download_tasks(tasks: &[ModpackDownloadTask]) -> Result<u64, String> {
    if tasks.len() > MAX_MODPACK_MANIFEST_FILES {
        return Err(format!(
            "整合包下载任务数量超过限制: {} > {}",
            tasks.len(),
            MAX_MODPACK_MANIFEST_FILES
        ));
    }
    let mut total_size = 0u64;
    for task in tasks {
        if task.urls.is_empty() {
            return Err("整合包存在没有下载地址的文件".to_string());
        }
        if task
            .urls
            .iter()
            .any(|url| url.len() > MAX_MODPACK_URL_LENGTH)
        {
            return Err("整合包下载地址过长".to_string());
        }
        if let Some(size) = task.expected_size {
            if size == 0 || size > MAX_MODPACK_ENTRY_SIZE {
                return Err(format!("整合包单个下载文件超过限制: {} bytes", size));
            }
            total_size = total_size
                .checked_add(size)
                .ok_or_else(|| "整合包下载总大小溢出".to_string())?;
            if total_size > MAX_MODPACK_TOTAL_SIZE {
                return Err(format!("整合包下载总大小超过限制: {} bytes", total_size));
            }
        }
    }
    Ok(total_size)
}

fn mark_modpack_task_done(
    request_id: &str,
    info_by_id: &HashMap<String, ModpackTaskInfo>,
    categories: &HashMap<String, CategoryCounter>,
    completed: &Mutex<HashSet<String>>,
) {
    let mut completed = completed.lock().unwrap();
    if !completed.insert(request_id.to_string()) {
        return;
    }
    drop(completed);

    if let Some(info) = info_by_id.get(request_id) {
        if let Some(counter) = categories.get(&info.category) {
            counter.done.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn is_cancel_related_error(error: &str) -> bool {
    error.contains("cancelled")
        || error.contains("download cancelled")
        || error.contains("用户取消")
}

fn ensure_modpack_not_cancelled(cancel_name: &str) -> Result<(), String> {
    if crate::instance::is_cancelled(cancel_name) {
        Err("用户取消安装".to_string())
    } else {
        Ok(())
    }
}

fn fetch_curseforge_json_controlled(
    client: &reqwest::blocking::Client,
    method: reqwest::Method,
    url: &str,
    body: Option<serde_json::Value>,
    cancel_name: &str,
    throttle: &CurseForgeApiThrottle,
    attempts: usize,
) -> Result<serde_json::Value, String> {
    let attempts = attempts.max(1);
    let mut last_error = String::new();
    for attempt in 0..attempts {
        let headers = if url.starts_with(CF_OFFICIAL_API_BASE) {
            vec![("x-api-key".to_string(), cf_api_key())]
        } else {
            Vec::new()
        };
        match fetch_json_request_cancelable(
            client,
            method.clone(),
            url,
            headers,
            body.clone(),
            cancel_name,
            Duration::from_secs(60),
        ) {
            Ok(json) => return Ok(json),
            Err(error) if is_cancel_related_error(&error) => return Err(error),
            Err(error) => {
                throttle.record_failure(url, &error);
                last_error = error;
                if curseforge_api_requires_cooldown(&last_error) {
                    break;
                }
                if attempt + 1 < attempts {
                    let retry_until = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < retry_until {
                        ensure_modpack_not_cancelled(cancel_name)?;
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
    }
    Err(last_error)
}

fn fetch_curseforge_json_from_sources<T>(
    client: &reqwest::blocking::Client,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
    use_mirror: bool,
    cancel_name: &str,
    throttle: &CurseForgeApiThrottle,
    attempts: usize,
    mut validate: impl FnMut(serde_json::Value) -> Result<T, String>,
) -> Result<T, String> {
    let urls = curseforge_api_urls(path, use_mirror).to_vec();
    let mut errors = Vec::new();
    let mut identity_error = None;
    let (ready, _) = split_curseforge_api_urls_by_cooldown(&urls, throttle);
    for url in ready {
        ensure_modpack_not_cancelled(cancel_name)?;
        if throttle.remaining(&url).is_some() {
            continue;
        }
        match fetch_curseforge_json_controlled(
            client,
            method.clone(),
            &url,
            body.clone(),
            cancel_name,
            throttle,
            attempts,
        ).and_then(&mut validate) {
            Ok(json) => return Ok(json),
            Err(error) if is_cancel_related_error(&error) => return Err(error),
            Err(error) => {
                if error.starts_with(CF_FILE_IDENTITY_MISMATCH) { identity_error = Some(error.clone()); }
                errors.push(format!("{}: {}", url, error));
            }
        }
    }

    // 健康来源全部失败后，才等待仍在冷却的来源，避免阻塞后续可用候选。
    let (_, mut cooling) = split_curseforge_api_urls_by_cooldown(&urls, throttle);
    cooling.sort_by_key(|(_, remaining)| *remaining);
    let mut waited_sources = HashSet::new();
    for (url, _) in cooling {
        let source = curseforge_api_source(&url);
        if !waited_sources.insert(source) {
            continue;
        }
        throttle.wait_until_ready(cancel_name, &url)?;
        match fetch_curseforge_json_controlled(
            client,
            method.clone(),
            &url,
            body.clone(),
            cancel_name,
            throttle,
            attempts,
        ).and_then(&mut validate) {
            Ok(json) => return Ok(json),
            Err(error) if is_cancel_related_error(&error) => return Err(error),
            Err(error) => {
                if error.starts_with(CF_FILE_IDENTITY_MISMATCH) { identity_error = Some(error.clone()); }
                errors.push(format!("{}: {}", url, error));
            }
        }
    }
    if let Some(error) = identity_error { return Err(error); }
    Err(format!(
        "CurseForge 所有 API 来源均失败: {}",
        errors.join(" | ")
    ))
}

fn merge_curseforge_project_class_ids(
    json: &serde_json::Value,
    pending: &mut HashSet<u32>,
    classes: &mut HashMap<u32, u64>,
) -> usize {
    let mut resolved = 0;
    let Some(projects) = json["data"].as_array() else {
        return resolved;
    };
    for project in projects {
        let project_id = project["id"].as_u64().unwrap_or(0) as u32;
        let class_id = project["classId"].as_u64().unwrap_or(0);
        if class_id > 0 && pending.remove(&project_id) {
            classes.insert(project_id, class_id);
            resolved += 1;
        }
    }
    resolved
}

fn fetch_curseforge_project_classes_from_url(
    client: &reqwest::blocking::Client,
    url: &str,
    project_ids: &[u32],
    pending: &mut HashSet<u32>,
    classes: &mut HashMap<u32, u64>,
    cancel_name: &str,
    throttle: &CurseForgeApiThrottle,
) -> Result<(), String> {
    let requested = project_ids
        .iter()
        .filter(|project_id| pending.contains(project_id))
        .copied()
        .collect::<Vec<_>>();
    if requested.is_empty() {
        return Ok(());
    }
    let body = serde_json::json!({ "modIds": requested, "filterPcOnly": true });
    let json = fetch_curseforge_json_controlled(
        client,
        reqwest::Method::POST,
        url,
        Some(body),
        cancel_name,
        throttle,
        CF_API_RETRY_ATTEMPTS,
    )?;
    merge_curseforge_project_class_ids(&json, pending, classes);
    ensure_modpack_not_cancelled(cancel_name)
}

fn fetch_curseforge_project_class_ids(
    client: &reqwest::blocking::Client,
    project_ids: &[u32],
    use_mirror: bool,
    cancel_name: &str,
    throttle: &CurseForgeApiThrottle,
) -> Result<(HashMap<u32, u64>, Vec<u32>), String> {
    let urls = curseforge_api_urls("/v1/mods", use_mirror).to_vec();
    let mut pending = project_ids.iter().copied().collect::<HashSet<_>>();
    let mut classes = HashMap::new();
    let mut errors = Vec::new();
    let (ready, _) = split_curseforge_api_urls_by_cooldown(&urls, throttle);
    for url in ready {
        if pending.is_empty() {
            break;
        }
        if throttle.remaining(&url).is_some() {
            continue;
        }
        match fetch_curseforge_project_classes_from_url(
            client,
            &url,
            project_ids,
            &mut pending,
            &mut classes,
            cancel_name,
            throttle,
        ) {
            Ok(()) => {}
            Err(error) if is_cancel_related_error(&error) => return Err(error),
            Err(error) => errors.push(format!("{}: {}", url, error)),
        }
    }

    if !pending.is_empty() {
        let (_, mut cooling) = split_curseforge_api_urls_by_cooldown(&urls, throttle);
        cooling.sort_by_key(|(_, remaining)| *remaining);
        let mut waited_sources = HashSet::new();
        for (url, _) in cooling {
            if pending.is_empty() {
                break;
            }
            let source = curseforge_api_source(&url);
            if !waited_sources.insert(source) {
                continue;
            }
            throttle.wait_until_ready(cancel_name, &url)?;
            match fetch_curseforge_project_classes_from_url(
                client,
                &url,
                project_ids,
                &mut pending,
                &mut classes,
                cancel_name,
                throttle,
            ) {
                Ok(()) => {}
                Err(error) if is_cancel_related_error(&error) => return Err(error),
                Err(error) => errors.push(format!("{}: {}", url, error)),
            }
        }
    }

    if !errors.is_empty() {
        eprintln!("[cf] 项目 classId 来源异常: {}", errors.join(" | "));
    }
    let missing = project_ids
        .iter()
        .filter(|project_id| pending.contains(project_id))
        .copied()
        .collect::<Vec<_>>();
    Ok((classes, missing))
}

struct CancelableProbeResponse {
    status: reqwest::StatusCode,
    final_url: reqwest::Url,
    content_disposition: Option<String>,
    content_type: Option<String>,
    content_length: Option<u64>,
}

fn fetch_response_cancelable(
    url: &str,
    cancel_name: &str,
    timeout: Duration,
) -> Result<CancelableProbeResponse, String> {
    ensure_modpack_not_cancelled(cancel_name)?;
    let cancel = crate::instance::install_cancel_flag(cancel_name)
        .ok_or_else(|| "安装任务已结束".to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("创建探测运行时失败: {}", error))?;
    let client = reqwest::Client::builder()
        .connect_timeout(timeout.min(Duration::from_secs(10)))
        .build()
        .map_err(|error| format!("创建探测客户端失败: {}", error))?;
    let url = url.to_string();

    runtime.block_on(async move {
        let request = client.get(&url).timeout(timeout).send();
        tokio::pin!(request);
        loop {
            tokio::select! {
                result = &mut request => {
                    let response = result.map_err(|error| error.to_string())?;
                    return Ok(CancelableProbeResponse {
                        status: response.status(),
                        final_url: response.url().clone(),
                        content_disposition: response.headers()
                            .get("content-disposition")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string),
                        content_type: response
                            .headers()
                            .get(reqwest::header::CONTENT_TYPE)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string),
                        content_length: response.content_length(),
                    });
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err("用户取消安装".to_string());
                    }
                }
            }
        }
    })
}

fn validate_curseforge_blind_response(
    response: &CancelableProbeResponse,
    file_name: &str,
) -> Result<u64, String> {
    let size = response
        .content_length
        .filter(|size| *size > 0)
        .ok_or_else(|| "CurseForge CDN 响应缺少有效文件大小".to_string())?;
    if size > MAX_MODPACK_ENTRY_SIZE {
        return Err(format!("CurseForge CDN 文件超过单文件限制: {} bytes", size));
    }

    let content_type = response
        .content_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.starts_with("text/")
        || content_type.contains("html")
        || content_type.contains("xml")
        || content_type.contains("json")
    {
        return Err(format!(
            "CurseForge CDN 返回疑似错误页面 (Content-Type: {})",
            content_type
        ));
    }
    let extension = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(extension.as_str(), "html" | "htm" | "xml" | "json" | "txt") {
        return Err(format!(
            "CurseForge CDN 文件扩展名不适合安装: {}",
            file_name
        ));
    }
    Ok(size)
}

fn download_modpack_tasks_with_engine(
    tasks: Vec<ModpackDownloadTask>,
    inst_dir: &Path,
    categories: Arc<HashMap<String, CategoryCounter>>,
    cancel_name: String,
    declared_download_size: u64,
) -> Result<(), ModpackDownloadError> {
    if tasks.is_empty() {
        return Ok(());
    }

    let mut requests = Vec::with_capacity(tasks.len());
    let mut info_by_id = HashMap::new();
    let unknown_size_budget = Arc::new(DownloadByteBudget::new(
        MAX_MODPACK_TOTAL_SIZE - declared_download_size,
    ));
    for (index, task) in tasks.iter().enumerate() {
        let mut request = build_download_request(index, task);
        if task.expected_size.is_none() {
            request = request.with_byte_budget(unknown_size_budget.clone());
        }
        let first_url = task.urls.first().cloned().unwrap_or_default();
        info_by_id.insert(
            request.id.clone(),
            ModpackTaskInfo {
                category: classify_modpack_path(inst_dir, &task.dest).to_string(),
                first_url,
            },
        );
        requests.push(request);
    }

    let options = modpack_download_options();
    let pool = install_download_pool(&cancel_name, options.max_global_connections);
    let manager = DownloadManager::with_options_and_pool(options, pool)
        .map_err(|message| ModpackDownloadError::new(0, info_by_id.len(), message))?;
    let _manager_registration = register_download_manager(&cancel_name, &manager);

    let info_for_event = Arc::new(info_by_id.clone());
    let completed_for_event = Arc::new(Mutex::new(HashSet::new()));
    let categories_for_event = categories.clone();
    let completed_event = completed_for_event.clone();
    let outcomes = manager.download_many(requests, move |event| match event {
        DownloadEvent::FileFinished(result) => {
            mark_modpack_task_done(
                &result.request_id,
                &info_for_event,
                &categories_for_event,
                &completed_event,
            );
        }
        DownloadEvent::FileFailed {
            request_id, error, ..
        } => {
            if !is_cancel_related_error(&error) {
                let first_url = info_for_event
                    .get(&request_id)
                    .map(|info| info.first_url.as_str())
                    .unwrap_or("");
                eprintln!("[modpack] 文件下载失败事件: {} -> {}", first_url, error);
            }
        }
        _ => {}
    });

    let mut errors = Vec::new();
    for outcome in outcomes {
        match outcome {
            DownloadOutcome::Finished(_) => {}
            DownloadOutcome::Failed {
                request_id, error, ..
            } => {
                let first_url = info_by_id
                    .get(&request_id)
                    .map(|info| info.first_url.clone())
                    .unwrap_or_default();
                errors.push(format!("{}: {}", first_url, error));
            }
        }
    }

    let was_cancelled = crate::instance::is_cancelled(&cancel_name);
    if errors.is_empty() {
        if was_cancelled {
            return Err(ModpackDownloadError::cancelled(
                info_by_id.len(),
                "用户取消下载",
            ));
        }
        return Ok(());
    }
    if was_cancelled && errors.iter().all(|error| is_cancel_related_error(error)) {
        return Err(ModpackDownloadError::cancelled(
            info_by_id.len(),
            "用户取消下载",
        ));
    }

    let total_files = info_by_id.len();
    for error in &errors {
        eprintln!("[modpack] 失败: {}", error);
    }
    let sample = errors
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    let message = format!(
        "整合包文件下载失败: {}/{} 个文件失败。{}",
        errors.len(),
        total_files,
        sample
    );
    Err(ModpackDownloadError::new(
        errors.len(),
        total_files,
        message,
    ))
}

fn curseforge_target_dir(
    class_id: Option<u64>,
    item: &serde_json::Value,
    file_name: &str,
    file_id: u32,
    inst_dir: &Path,
) -> (PathBuf, &'static str) {
    match class_id {
        Some(6) => (inst_dir.join("mods"), "mod"),
        Some(12) => (inst_dir.join("resourcepacks"), "材质包"),
        Some(6552) => (inst_dir.join("shaderpacks"), "光影"),
        Some(17) => (inst_dir.join("saves"), "存档"),
        _ if Path::new(file_name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("zip")) =>
        {
            // 缺少明确的项目类型时按文件 ID 隔离下载，读取归档后才能决定最终目录。
            (
                inst_dir.join(CF_UNCLASSIFIED_DIR).join(file_id.to_string()),
                "待识别",
            )
        }
        _ => detect_target_dir(item, file_name, inst_dir),
    }
}

fn resolve_curseforge_file_task(
    client: &reqwest::blocking::Client,
    project_id: u32,
    file_id: u32,
    class_id: Option<u64>,
    inst_dir: &Path,
    cancel_name: &str,
    throttle: &CurseForgeApiThrottle,
    use_mirror: bool,
) -> Result<ModpackDownloadTask, String> {
    ensure_modpack_not_cancelled(cancel_name)?;
    let api_path = format!("/v1/mods/{}/files/{}", project_id, file_id);
    let mut task = fetch_curseforge_json_from_sources(
        client, reqwest::Method::GET, &api_path, None, use_mirror, cancel_name, throttle, 1,
        |json| curseforge_file_task_from_metadata(
            &json["data"], project_id, file_id, class_id, inst_dir, use_mirror,
        ),
    )?;
    let download_url_api = format!("/v1/mods/{project_id}/files/{file_id}/download-url");
    let result = fetch_curseforge_json_from_sources(
        client, reqwest::Method::GET, &download_url_api, None, use_mirror, cancel_name, throttle, 1,
        |json| {
            let url = json["data"].as_str().unwrap_or_default().trim();
            if !reqwest::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "https" | "http") && url.has_host()) {
                return Err("CurseForge 未返回有效的文件地址".to_string());
            }
            let urls = ordered_mod_download_urls(vec![url.to_string()], false, task.sha1.is_some());
            urls.into_iter().next().ok_or_else(|| "CurseForge 未返回可用下载地址".to_string())
        },
    );
    match result {
        Ok(url) => {
            if let Some(source) = task.curseforge_source.as_mut() { source.add_platform_download(&url); }
            append_unique_urls(&mut task.urls, vec![url]);
            task.urls = ordered_mod_download_urls(task.urls, use_mirror, task.sha1.is_some());
        }
        Err(error) if is_cancel_related_error(&error) => return Err(error),
        Err(error) => eprintln!("[cf] 下载地址 API 失败，继续使用 CDN 候选: {error}"),
    }
    ensure_modpack_not_cancelled(cancel_name)?;
    Ok(task)
}

fn curseforge_file_task_from_metadata(
    item: &serde_json::Value, project_id: u32, file_id: u32, class_id: Option<u64>,
    inst_dir: &Path, use_mirror: bool,
) -> Result<ModpackDownloadTask, String> {
    if !curseforge_file_has_expected_identity(item, project_id, file_id)? {
        return Err(format!("CurseForge 文件缺少归属信息: p={project_id} f={file_id}"));
    }
    let raw_name = item["fileName"].as_str().ok_or("CurseForge 文件缺少文件名")?;
    let name = safe_path_name(raw_name, "文件名")?;
    let expected_size = parse_curseforge_file_size(item, project_id, file_id)?;
    let sha1 = sha1_from_curseforge_hashes(&item["hashes"]);
    let (target, _) = curseforge_target_dir(class_id, item, &name, file_id, inst_dir);
    let mut urls = cf_cdn_urls(file_id, &name);
    if let Some(url) = item["downloadUrl"].as_str() {
        append_unique_urls(&mut urls, vec![url.to_string()]);
    }
    let urls = ordered_mod_download_urls(urls, use_mirror, sha1.is_some());
    if urls.is_empty() { return Err(format!("CurseForge 文件缺少可信下载地址: p={project_id} f={file_id}")); }
    Ok(ModpackDownloadTask {
        urls, dest: target.join(name), sha1, sha512: None, expected_size,
        restrict_modpack_sources: false,
        curseforge_source: CurseForgeFileSource::from_platform_file(item, project_id, file_id, class_id),
    })
}

fn merge_curseforge_batch_response(
    json: &serde_json::Value, requested: &HashSet<u32>, file_map: &HashMap<u32, (u32, u32)>,
    pid_class: &HashMap<u32, u64>, inst_dir: &Path, use_mirror: bool,
    accepted: &mut HashMap<u32, ModpackDownloadTask>, identity_conflicts: &mut HashSet<u32>,
) -> Result<(), String> {
    let data = json["data"].as_array().ok_or("CurseForge 批量文件格式无效")?;
    for item in data {
        let Some(fid) = item["id"].as_u64().and_then(|n| u32::try_from(n).ok()) else { continue };
        if !requested.contains(&fid) || accepted.contains_key(&fid) { continue; }
        let Some(&(pid, _)) = file_map.get(&fid) else { continue };
        match curseforge_file_task_from_metadata(
            item, pid, fid, pid_class.get(&pid).copied(), inst_dir, use_mirror,
        ) {
            Ok(task) => { accepted.insert(fid, task); }
            Err(error) if error.starts_with(CF_FILE_IDENTITY_MISMATCH) => {
                identity_conflicts.insert(fid);
            }
            Err(_) => {}
        }
    }
    // 保留已核对归属的文件，只有漏项、错项继续从下一来源补齐。
    if accepted.len() == requested.len() { Ok(()) }
    else { Err(format!("仍有 {} 个文件缺少有效元数据", requested.len() - accepted.len())) }
}

fn curseforge_file_has_expected_identity(
    item: &serde_json::Value,
    project_id: u32,
    file_id: u32,
) -> Result<bool, String> {
    let actual_project = item["modId"].as_u64();
    let actual_file = item["id"].as_u64();
    if actual_project.is_some_and(|id| id != u64::from(project_id))
        || actual_file.is_some_and(|id| id != u64::from(file_id))
    {
        return Err(format!(
            "{}: p={} f={}",
            CF_FILE_IDENTITY_MISMATCH, project_id, file_id
        ));
    }
    Ok(actual_project.is_some() && actual_file.is_some())
}

fn parse_curseforge_file_size(
    item: &serde_json::Value,
    project_id: u32,
    file_id: u32,
) -> Result<Option<u64>, String> {
    let Some(value) = item.get("fileLength") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let size = value.as_u64().ok_or_else(|| {
        format!(
            "CurseForge 文件大小字段无效: p={} f={}",
            project_id, file_id
        )
    })?;
    if size == 0 || size > MAX_MODPACK_ENTRY_SIZE {
        return Err(format!(
            "CurseForge 文件大小超出限制: p={} f={} size={}",
            project_id, file_id, size
        ));
    }
    Ok(Some(size))
}

fn resolve_curseforge_blind_file_task(
    project_id: u32,
    file_id: u32,
    class_id: Option<u64>,
    inst_dir: &Path,
    cancel_name: &str,
    use_mirror: bool,
) -> Result<ModpackDownloadTask, String> {
    ensure_modpack_not_cancelled(cancel_name)?;
    let (first, second) = curseforge_cdn_parts(file_id);
    let probe_urls = ordered_mod_download_urls(
        vec![
            format!("https://mediafilez.forgecdn.net/files/{}/{}", first, second),
            format!("https://edge.forgecdn.net/files/{}/{}", first, second),
        ],
        use_mirror,
        false,
    );
    let mut last_err = String::new();
    let mut resolved_dest: Option<PathBuf> = None;
    let mut resolved_size: Option<u64> = None;
    let mut resolved_urls = Vec::new();
    for url in probe_urls {
        ensure_modpack_not_cancelled(cancel_name)?;
        match fetch_response_cancelable(&url, cancel_name, Duration::from_secs(60)) {
            Ok(resp) if resp.status.is_success() => {
                ensure_modpack_not_cancelled(cancel_name)?;
                if !crate::downloader::request::is_platform_cdn_url(&resp.final_url) {
                    last_err = format!("{}: CDN 返回了非平台下载地址", url);
                    continue;
                }
                let final_url = resp.final_url.to_string();
                let file_name = response_file_name(
                    &resp.final_url,
                    resp.content_disposition.as_deref(),
                    &second,
                )
                .unwrap_or_else(|| format!("{}-{}.jar", project_id, file_id));
                let file_name = match safe_path_name(&file_name, "文件名") {
                    Ok(file_name) => file_name,
                    Err(error) => {
                        last_err = format!("{}: {}", url, error);
                        continue;
                    }
                };
                let content_length = match validate_curseforge_blind_response(&resp, &file_name) {
                    Ok(size) => size,
                    Err(error) => {
                        last_err = format!("{}: {}", url, error);
                        continue;
                    }
                };
                let empty_json = serde_json::json!({});
                let (target_dir, file_type) =
                    curseforge_target_dir(class_id, &empty_json, &file_name, file_id, inst_dir);
                if file_type != "mod" {
                    eprintln!(
                        "[cf] CDN盲猜分类: {} → {} ({}) [classId={}]",
                        file_name,
                        target_dir.display(),
                        file_type,
                        class_id.unwrap_or(0)
                    );
                }
                if resolved_dest.is_none() {
                    resolved_dest = Some(target_dir.join(file_name));
                    resolved_size = Some(content_length);
                }
                append_unique_urls(&mut resolved_urls, vec![final_url]);
            }
            Ok(resp) => {
                last_err = format!("{} HTTP {}", url, resp.status);
            }
            Err(e) => {
                last_err = format!("{}: {}", url, e);
            }
        }
        ensure_modpack_not_cancelled(cancel_name)?;
    }
    if let Some(dest) = resolved_dest {
        let resolved_urls = ordered_mod_download_urls(resolved_urls, use_mirror, false);
        if !resolved_urls.is_empty() {
            return Ok(ModpackDownloadTask {
                urls: resolved_urls,
                dest,
                sha1: None,
                sha512: None,
                expected_size: resolved_size,
                restrict_modpack_sources: false,
                curseforge_source: None,
            });
        }
    }
    Err(format!(
        "CurseForge CDN 盲猜解析失败: p={} f={} ({})",
        project_id, file_id, last_err
    ))
}

fn curseforge_cdn_parts(file_id: u32) -> (String, String) {
    ((file_id / 1000).to_string(), (file_id % 1000).to_string())
}

fn append_missing_curseforge_file_ids(
    requested: &[u32],
    returned: &std::collections::HashSet<u32>,
    file_map: &std::collections::HashMap<u32, (u32, u32)>,
    unresolved: &mut Vec<UnresolvedCurseForgeFile>,
) {
    for file_id in requested {
        if !returned.contains(file_id) {
            if let Some(&(project_id, file_id)) = file_map.get(file_id) {
                push_unresolved_curseforge_file(unresolved, project_id, file_id, true);
            }
        }
    }
}

fn append_failed_curseforge_batch_ids(
    requested: &[u32],
    file_map: &HashMap<u32, (u32, u32)>,
    unresolved: &mut Vec<UnresolvedCurseForgeFile>,
) {
    for file_id in requested {
        if let Some(&(project_id, file_id)) = file_map.get(file_id) {
            // 批量元数据失败后必须先尝试单文件 API，只有单文件也失败才猜测 CDN。
            push_unresolved_curseforge_file(unresolved, project_id, file_id, true);
        }
    }
}

fn push_unresolved_curseforge_file(
    unresolved: &mut Vec<UnresolvedCurseForgeFile>,
    project_id: u32,
    file_id: u32,
    try_individual_api: bool,
) {
    if let Some(existing) = unresolved
        .iter_mut()
        .find(|item| item.project_id == project_id && item.file_id == file_id)
    {
        existing.try_individual_api |= try_individual_api;
        return;
    }
    unresolved.push(UnresolvedCurseForgeFile {
        project_id,
        file_id,
        try_individual_api,
    });
}

fn resolve_unresolved_curseforge_files(
    client: Option<&reqwest::blocking::Client>,
    unresolved: &[UnresolvedCurseForgeFile],
    identity_conflicts: &HashSet<u32>,
    pid_class: &HashMap<u32, u64>,
    inst_dir: &Path,
    cancel_name: &str,
    throttle: &CurseForgeApiThrottle,
    use_mirror: bool,
) -> Result<Vec<ModpackDownloadTask>, String> {
    let mut resolved = Vec::with_capacity(unresolved.len());
    for chunk in unresolved.chunks(CF_FALLBACK_CONCURRENCY) {
        ensure_modpack_not_cancelled(cancel_name)?;
        let results = std::thread::scope(|scope| {
            let handles = chunk
                .iter()
                .map(|entry| {
                    scope.spawn(move || {
                        if entry.try_individual_api {
                            let Some(client) = client else {
                                return resolve_curseforge_blind_file_task(
                                    entry.project_id,
                                    entry.file_id,
                                    pid_class.get(&entry.project_id).copied(),
                                    inst_dir,
                                    cancel_name,
                                    use_mirror,
                                );
                            };
                            match resolve_curseforge_file_task(
                                client,
                                entry.project_id,
                                entry.file_id,
                                pid_class.get(&entry.project_id).copied(),
                                inst_dir,
                                cancel_name,
                                throttle,
                                use_mirror,
                            ) {
                                Ok(task) => return Ok(task),
                                // 已知归属冲突时，不能用没有项目归属信息的 CDN 探测替代。
                                Err(error)
                                    if is_cancel_related_error(&error)
                                        || error.starts_with(CF_FILE_IDENTITY_MISMATCH) =>
                                {
                                    return Err(error);
                                }
                                Err(error) if identity_conflicts.contains(&entry.file_id) => {
                                    return Err(format!("{}: p={} f={}，{}", CF_FILE_IDENTITY_MISMATCH,
                                        entry.project_id, entry.file_id, error));
                                }
                                Err(error) => {
                                    eprintln!("[cf] 单文件 API 解析失败，改用 CDN 探测: {}", error)
                                }
                            }
                        }
                        resolve_curseforge_blind_file_task(
                            entry.project_id,
                            entry.file_id,
                            pid_class.get(&entry.project_id).copied(),
                            inst_dir,
                            cancel_name,
                            use_mirror,
                        )
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("CurseForge 解析线程异常退出".to_string()))
                })
                .collect::<Vec<_>>()
        });
        for result in results {
            resolved.push(result?);
        }
    }
    Ok(resolved)
}

fn response_file_name(
    final_url: &reqwest::Url,
    content_disposition: Option<&str>,
    fallback_path: &str,
) -> Option<String> {
    let from_url = final_url
        .path_segments()
        .and_then(|mut parts| parts.next_back())
        .map(|name| name.split('?').next().unwrap_or(name))
        .map(percent_decode_simple)
        .filter(|name| !name.is_empty() && name != fallback_path);
    if from_url.is_some() {
        return from_url;
    }

    content_disposition.and_then(disposition_file_name)
}

fn disposition_file_name(header: &str) -> Option<String> {
    let mut quoted = false;
    let mut escaped = false;
    // 引号中的分号属于文件名，不能分割成另一个参数。
    let parameters = header.split(|ch| {
        if std::mem::take(&mut escaped) {
            return false;
        }
        match ch {
            '"' => quoted = !quoted,
            '\\' if quoted => escaped = true,
            ';' if !quoted => return true,
            _ => {}
        }
        false
    });

    let mut fallback = None;
    for parameter in parameters.skip(1) {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        let Some(value) = value
            .strip_prefix('"')
            .map_or(Some(value), |value| value.strip_suffix('"'))
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if name.eq_ignore_ascii_case("filename*") {
            let extended = value
                .split_once('\'')
                .filter(|(charset, _)| charset.eq_ignore_ascii_case("UTF-8"))
                .and_then(|(_, value)| value.split_once('\''))
                .and_then(|(_, encoded)| urlencoding::decode(encoded).ok())
                .filter(|decoded| !decoded.is_empty());
            if let Some(name) = extended {
                return Some(name.into_owned());
            }
        } else if name.eq_ignore_ascii_case("filename") && fallback.is_none() {
            fallback = Some(percent_decode_simple(value));
        }
    }
    fallback
}

fn percent_decode_simple(value: &str) -> String {
    let mut out = Vec::new();
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(hex) = u8::from_str_radix(
                std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or(""),
                16,
            ) {
                out.push(hex);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

fn collect_save_archives(tasks: &[ModpackDownloadTask], inst_dir: &Path) -> Vec<PathBuf> {
    let saves_dir = inst_dir.join("saves");
    tasks
        .iter()
        .filter(|task| task.dest.parent() == Some(saves_dir.as_path()))
        .filter(|task| {
            task.dest
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
        })
        .map(|task| task.dest.clone())
        .collect()
}

fn curseforge_zip_content_dir(
    path: &Path,
    cancel_name: &str,
    allow_legacy_forge_zip: bool,
) -> Result<&'static str, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    validate_modpack_archive_cancelable(&mut archive, cancel_name)?;
    let mut shader = false;
    let mut resource = false;
    let mut world = false;
    for index in 0..archive.len() {
        ensure_modpack_not_cancelled(cancel_name)?;
        let entry = archive.by_index(index).map_err(|error| error.to_string())?;
        if !entry.is_file() {
            continue;
        }
        let entry_path = entry.enclosed_name().ok_or("归档包含无效路径")?;
        if entry_path.starts_with("shaders") && entry_path != Path::new("shaders") {
            shader = true;
        }
        if entry_path == Path::new("pack.mcmeta") {
            resource = true;
        }
        if entry_path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("level.dat"))
        {
            world = true;
        }
    }
    match (shader, resource, world) {
        (true, _, false) => Ok("shaderpacks"),
        (false, true, false) => Ok("resourcepacks"),
        (false, false, true) => Ok("saves"),
        (false, false, false)
            if allow_legacy_forge_zip && crate::mod_analyzer::is_legacy_forge_zip_mod(path)? =>
        {
            Ok("mods")
        }
        _ => Err("归档内容无法确定属于光影、资源包或存档".to_string()),
    }
}

fn place_unclassified_curseforge_archives(
    archives: &[PathBuf],
    inst_dir: &Path,
    cancel_name: &str,
    allow_legacy_forge_zip: bool,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut placements = Vec::new();
    for staged in archives {
        ensure_modpack_not_cancelled(cancel_name)?;
        crate::downloader::fs::ensure_managed_path_safe(staged)?;
        let name = staged.file_name().ok_or("待识别的整合包文件缺少文件名")?;
        let category = curseforge_zip_content_dir(staged, cancel_name, allow_legacy_forge_zip).map_err(|error| {
            format!(
                "识别 CurseForge 文件 {} 失败: {}",
                name.to_string_lossy(),
                error
            )
        })?;
        let target_dir = inst_dir.join(category);
        let dest = target_dir.join(name);
        crate::downloader::fs::ensure_managed_path_safe(&dest)?;
        std::fs::create_dir_all(&target_dir).map_err(|error| error.to_string())?;
        if dest.try_exists().map_err(|error| error.to_string())? {
            return Err(format!("整合包文件目标已存在: {}", dest.display()));
        }
        crate::mod_update::move_content_to_vacant_path(staged, &dest)
            .map_err(|error| format!("发布整合包文件失败: {}", error))?;
        // 此目录只对应一个文件 ID。使用非递归清理，异常内容交给实例安装回滚。
        std::fs::remove_dir(staged.parent().ok_or("整合包暂存路径无效")?)
            .map_err(|error| format!("清理整合包暂存目录失败: {}", error))?;
        placements.push((staged.clone(), dest));
    }
    if !archives.is_empty() {
        std::fs::remove_dir(inst_dir.join(CF_UNCLASSIFIED_DIR))
            .map_err(|error| format!("清理整合包暂存目录失败: {}", error))?;
    }
    Ok(placements)
}

fn collect_installed_curseforge_sources(
    inst_dir: &Path,
    candidates: Vec<(PathBuf, CurseForgeFileSource)>,
    relocated_paths: &HashMap<PathBuf, PathBuf>,
    cancel_name: &str,
) -> Result<Vec<(String, CurseForgeFileSource)>, String> {
    let mut installed = Vec::new();
    for (downloaded, source) in candidates {
        ensure_modpack_not_cancelled(cancel_name)?;
        let path = relocated_paths.get(&downloaded).unwrap_or(&downloaded);
        let Some(relative) = curseforge_source_relative_path(inst_dir, path) else {
            continue;
        };
        crate::downloader::fs::ensure_managed_path_safe(path)?;
        let actual = match crate::instance::install_cancel_flag(cancel_name) {
            Some(flag) => crate::downloader::fs::hash_file_sha1_with_cancel(path, &flag),
            None => crate::downloader::fs::hash_file_sha1(path),
        };
        ensure_modpack_not_cancelled(cancel_name)?;
        let actual = actual.map_err(|error| {
            format!(
                "核对整合包最终文件 {} 的 CurseForge 来源失败: {error}",
                path.display()
            )
        })?;
        // 覆盖文件可能替换平台制品，只有最终字节仍匹配官方摘要才保留来源。
        if actual.eq_ignore_ascii_case(&source.sha1) {
            installed.push((relative, source));
        }
    }
    Ok(installed)
}

fn validate_modpack_archive_cancelable<R>(
    archive: &mut zip::ZipArchive<R>,
    cancel_name: &str,
) -> Result<(), String>
where
    R: std::io::Read + std::io::Seek,
{
    if crate::instance::install_cancel_flag(cancel_name).is_none() {
        return super::validate_modpack_archive(archive);
    }
    ensure_modpack_not_cancelled(cancel_name)?;
    super::validate_modpack_archive_with_check(archive, || {
        ensure_modpack_not_cancelled(cancel_name)
    })
}

fn find_save_world_roots<R>(
    archive: &mut zip::ZipArchive<R>,
    cancel_name: &str,
) -> Result<HashSet<PathBuf>, String>
where
    R: std::io::Read + std::io::Seek,
{
    let mut world_roots = HashSet::new();
    for index in 0..archive.len() {
        ensure_modpack_not_cancelled(cancel_name)?;
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("读取存档条目失败: {}", error))?;
        let path = entry
            .enclosed_name()
            .ok_or_else(|| format!("存档包含不安全路径: {}", entry.name()))?;
        if !entry.is_file() || !is_level_dat(&path) {
            continue;
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        world_roots.insert(parent);
    }
    Ok(world_roots)
}

fn is_level_dat(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("level.dat"))
}

fn save_world_roots_are_disjoint(
    world_roots: &HashSet<PathBuf>,
    cancel_name: &str,
) -> Result<bool, String> {
    for root in world_roots {
        ensure_modpack_not_cancelled(cancel_name)?;
        for ancestor in root.ancestors().skip(1) {
            ensure_modpack_not_cancelled(cancel_name)?;
            if world_roots.contains(ancestor) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn save_world_reservation_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

fn available_save_world_dir(
    saves_dir: &Path,
    base_name: &str,
    reserved: &mut HashSet<String>,
    next_suffix: &mut HashMap<String, usize>,
    cancel_name: &str,
) -> Result<PathBuf, String> {
    let start = next_suffix.entry(base_name.to_lowercase()).or_default();
    // 相同目录名的下一个世界从未检查的后缀继续，避免反复查询磁盘。
    for index in *start..1000 {
        ensure_modpack_not_cancelled(cancel_name)?;
        let name = if index == 0 {
            base_name.to_string()
        } else {
            format!("{}-{}", base_name, index)
        };
        let candidate = saves_dir.join(name);
        let key = save_world_reservation_key(&candidate);
        if !reserved.contains(&key)
            && !candidate.try_exists().map_err(|error| error.to_string())?
        {
            reserved.insert(key);
            *start = index + 1;
            return Ok(candidate);
        }
    }
    Err(format!("无法为存档 '{}' 找到可用目录名", base_name))
}

#[derive(Debug, Eq, PartialEq)]
enum SaveArchiveInstallOutcome {
    Installed(Vec<PathBuf>),
    NotWorld,
    Ambiguous(String),
}

struct SaveWorldPlan {
    archive_root: PathBuf,
    target_dir: PathBuf,
    temp_dir: PathBuf,
}

fn cleanup_save_world_plans(plans: &[SaveWorldPlan]) {
    for plan in plans {
        let _ = std::fs::remove_dir_all(&plan.temp_dir);
    }
}

struct ModpackExtractionBudget {
    extracted: u64,
    limit: u64,
}

impl Default for ModpackExtractionBudget {
    fn default() -> Self {
        Self {
            extracted: 0,
            limit: MAX_MODPACK_TOTAL_SIZE,
        }
    }
}

impl ModpackExtractionBudget {
    fn account_read(&mut self, bytes: u64) -> Result<(), String> {
        let total = self
            .extracted
            .checked_add(bytes)
            .ok_or_else(|| "整合包实际展开大小溢出".to_string())?;
        if total > self.limit {
            return Err(format!("整合包实际总展开大小超过限制: {} bytes", total));
        }
        // 解压时按实际字节扣除共享预算，不能信任 ZIP 大小声明。
        self.extracted = total;
        Ok(())
    }
}

fn install_save_archive(
    archive_path: &Path,
    saves_dir: &Path,
    cancel_name: &str,
    budget: &mut ModpackExtractionBudget,
) -> Result<SaveArchiveInstallOutcome, String> {
    ensure_modpack_not_cancelled(cancel_name)?;
    let file = std::fs::File::open(archive_path)
        .map_err(|error| format!("打开存档压缩包失败: {}", error))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|error| format!("读取存档压缩包失败: {}", error))?;
    validate_modpack_archive_cancelable(&mut archive, cancel_name)?;
    let world_roots = find_save_world_roots(&mut archive, cancel_name)?;
    if world_roots.is_empty() {
        return Ok(SaveArchiveInstallOutcome::NotWorld);
    }
    if !save_world_roots_are_disjoint(&world_roots, cancel_name)? {
        return Ok(SaveArchiveInstallOutcome::Ambiguous(
            "检测到相互嵌套的世界根目录".to_string(),
        ));
    }
    let mut world_roots: Vec<_> = world_roots.into_iter().collect();
    world_roots.sort_unstable();

    let archive_name = archive_path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("world");
    crate::downloader::fs::ensure_managed_path_safe(saves_dir)?;
    std::fs::create_dir_all(saves_dir).map_err(|error| error.to_string())?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut reserved = HashSet::new();
    let mut next_suffix = HashMap::new();
    let mut plans = Vec::with_capacity(world_roots.len());
    let single_world = world_roots.len() == 1;
    for (index, world_root) in world_roots.into_iter().enumerate() {
        ensure_modpack_not_cancelled(cancel_name)?;
        let base_name = if single_world {
            archive_name
        } else {
            let Some(root_name) = world_root.file_name().and_then(|name| name.to_str()) else {
                return Ok(SaveArchiveInstallOutcome::Ambiguous(
                    "多个世界中存在无法命名的根目录".to_string(),
                ));
            };
            root_name
        };
        let world_name = safe_path_name(base_name, "存档目录名")?;
        let target_dir = available_save_world_dir(
            saves_dir, &world_name, &mut reserved, &mut next_suffix, cancel_name,
        )?;
        let temp_dir = saves_dir.join(format!(
            ".oaoi-world-{}-{}-{}",
            std::process::id(),
            nonce,
            index
        ));
        crate::downloader::fs::ensure_managed_path_safe(&temp_dir)?;
        plans.push(SaveWorldPlan {
            archive_root: world_root,
            target_dir,
            temp_dir,
        });
    }
    for (index, plan) in plans.iter().enumerate() {
        // 临时目录必须由本次创建；遇到重名时只清理已经创建的目录。
        let created = ensure_modpack_not_cancelled(cancel_name)
            .and_then(|()| std::fs::create_dir(&plan.temp_dir).map_err(|error| error.to_string()));
        if let Err(error) = created {
            cleanup_save_world_plans(&plans[..index]);
            return Err(error);
        }
    }

    let extract_result = (|| -> Result<(), String> {
        let plans_by_root: HashMap<_, _> = plans
            .iter()
            .map(|plan| (plan.archive_root.as_path(), plan))
            .collect();
        for index in 0..archive.len() {
            ensure_modpack_not_cancelled(cancel_name)?;
            let mut entry = archive
                .by_index(index)
                .map_err(|error| format!("读取存档条目失败: {}", error))?;
            let path = entry
                .enclosed_name()
                .ok_or_else(|| format!("存档包含不安全路径: {}", entry.name()))?;
            let mut matched = None;
            for ancestor in path.ancestors().skip(1) {
                ensure_modpack_not_cancelled(cancel_name)?;
                if let Some(plan) = plans_by_root.get(ancestor) {
                    matched = Some(*plan);
                    break;
                }
            }
            let Some(plan) = matched else {
                continue;
            };
            let relative = path
                .strip_prefix(&plan.archive_root)
                .map_err(|error| format!("解析存档路径失败: {}", error))?;
            if relative.as_os_str().is_empty() {
                continue;
            }
            // 统一世界元数据的文件名，兼容大小写不同的压缩包。
            let relative = if relative.parent() == Some(Path::new("")) && is_level_dat(relative) {
                if !entry.is_file() {
                    return Err("世界元数据 level.dat 必须是普通文件".to_string());
                }
                Path::new("level.dat")
            } else {
                relative
            };
            let relative = relative
                .to_str()
                .ok_or_else(|| format!("存档路径不是有效 UTF-8: {}", relative.display()))?;
            let destination = safe_join(&plan.temp_dir, relative)?;
            crate::downloader::fs::ensure_managed_path_safe(&destination)?;
            if entry.is_dir() {
                std::fs::create_dir_all(&destination).map_err(|error| error.to_string())?;
                continue;
            }
            if let Some(parent) = destination.parent() {
                crate::downloader::fs::ensure_managed_path_safe(parent)?;
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            crate::downloader::fs::ensure_managed_path_safe(&destination)?;
            let mut output = std::fs::File::create(&destination)
                .map_err(|error| format!("创建存档文件失败: {}", error))?;
            let mut copied = 0u64;
            let mut buffer = [0u8; 128 * 1024];
            loop {
                ensure_modpack_not_cancelled(cancel_name)?;
                let read = std::io::Read::read(&mut entry, &mut buffer)
                    .map_err(|error| format!("读取存档文件失败: {}", error))?;
                if read == 0 {
                    break;
                }
                copied = copied
                    .checked_add(read as u64)
                    .ok_or_else(|| "存档文件大小溢出".to_string())?;
                if copied > super::MAX_MODPACK_ENTRY_SIZE {
                    return Err(format!("存档文件超过限制: {}", path.display()));
                }
                budget.account_read(read as u64)?;
                std::io::Write::write_all(&mut output, &buffer[..read])
                    .map_err(|error| format!("写入存档文件失败: {}", error))?;
            }
        }
        for plan in &plans {
            ensure_modpack_not_cancelled(cancel_name)?;
            let level = plan.temp_dir.join("level.dat");
            crate::downloader::fs::ensure_managed_path_safe(&level)?;
            if !std::fs::symlink_metadata(&level).is_ok_and(|metadata| {
                metadata.is_file() && metadata.len() > 0
            }) {
                return Err("存档未生成有效的 level.dat，保留原压缩包".to_string());
            }
        }
        Ok(())
    })();
    drop(archive);

    if let Err(error) = extract_result {
        cleanup_save_world_plans(&plans);
        return Err(error);
    }
    let mut installed = Vec::with_capacity(plans.len());
    let published = (|| -> Result<(), String> {
        for plan in &plans {
            ensure_modpack_not_cancelled(cancel_name)?;
            crate::mod_update::move_content_to_vacant_path(&plan.temp_dir, &plan.target_dir)
                .map_err(|error| format!("安装存档目录失败: {}", error))?;
            installed.push(plan.target_dir.clone());
        }
        ensure_modpack_not_cancelled(cancel_name)?;
        std::fs::remove_file(archive_path)
            .map_err(|error| format!("清理存档压缩包失败: {}", error))
    })();
    if let Err(error) = published {
        cleanup_save_world_plans(&plans);
        for installed_dir in &installed {
            let _ = std::fs::remove_dir_all(installed_dir);
        }
        return Err(error);
    }
    Ok(SaveArchiveInstallOutcome::Installed(installed))
}

fn install_downloaded_save_archives(
    archives: &[PathBuf],
    inst_dir: &Path,
    cancel_name: &str,
    budget: &mut ModpackExtractionBudget,
) -> Result<(), String> {
    let saves_dir = inst_dir.join("saves");
    for archive in archives {
        ensure_modpack_not_cancelled(cancel_name)?;
        if !archive.exists() {
            continue;
        }
        match install_save_archive(archive, &saves_dir, cancel_name, budget)? {
            SaveArchiveInstallOutcome::Installed(worlds) => {
                eprintln!(
                    "[modpack] 存档已安装为 {} 个世界目录: {}",
                    worlds.len(),
                    archive.display()
                );
            }
            SaveArchiveInstallOutcome::NotWorld => {
                eprintln!(
                    "[modpack] 存档压缩包未包含 level.dat，保留原文件: {}",
                    archive.display()
                );
            }
            SaveArchiveInstallOutcome::Ambiguous(reason) => {
                eprintln!(
                    "[modpack] 存档压缩包结构歧义，保留原文件: {} ({})",
                    archive.display(),
                    reason
                );
            }
        }
    }
    Ok(())
}

fn create_modpack_default_language(inst_dir: &Path) -> Result<(), String> {
    let path = inst_dir.join("options.txt");
    crate::downloader::fs::ensure_managed_path_safe(&path)?;
    match std::fs::read_to_string(&path) {
        Ok(content)
            if content
                .trim_start_matches('\u{feff}')
                .lines()
                .any(|line| line.trim_start().starts_with("lang:")) =>
        {
            Ok(())
        }
        Ok(_) => crate::instance::set_minecraft_language(inst_dir, "zh_cn"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::instance::set_minecraft_language(inst_dir, "zh_cn")
        }
        // 旧整合包可能使用系统代码页，无法安全识别原选项时保留原始字节。
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Ok(()),
        Err(error) => Err(format!("读取整合包语言配置失败: {}", error)),
    }
}

pub fn do_install_modpack_inner<R: std::io::Read + std::io::Seek>(
    app: &tauri::AppHandle,
    archive: &mut zip::ZipArchive<R>,
    game_dir_input: &str,
    java_path: &str,
    java_mode: crate::installer::JavaSelectionMode,
    use_mirror: bool,
    meta: &ModpackMeta,
    inst_dir: &std::path::Path,
    game_dir: &std::path::Path,
    display_name: &str,
    cancel_name: &str,
    authorize_download: impl FnOnce() -> Result<(), String>,
) -> Result<String, String> {
    use crate::installer::fabric;
    use crate::installer::forge;
    use crate::installer::neoforge;
    use crate::installer::quilt;
    use crate::installer::vanilla;

    let inst_name = inst_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_string())
        .ok_or_else(|| "整合包名称无效".to_string())?;
    if crate::instance::is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string());
    }

    super::validate_declared_loader_version(&meta.loader_type, &meta.loader_version)?;
    let http = build_http_client(15, 180, 8)?;

    if inst_name.is_empty() {
        return Err("整合包名称无效".to_string());
    }
    crate::downloader::fs::ensure_managed_path_safe(inst_dir)?;
    std::fs::create_dir_all(inst_dir).map_err(|e| e.to_string())?;
    crate::downloader::fs::ensure_managed_path_safe(inst_dir)?;

    if crate::instance::is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string());
    }

    // 先校验覆盖路径并解析任务，再启动下载。
    validate_override_destinations_in_archive(archive, &meta.kind, inst_dir, cancel_name)?;
    let tasks: Vec<ModpackDownloadTask>;
    {
        let mods_dir = inst_dir.join("mods");
        crate::downloader::fs::ensure_managed_path_safe(&mods_dir)?;
        std::fs::create_dir_all(&mods_dir).map_err(|e| e.to_string())?;

        tasks = match &meta.kind {
            ModpackKind::Modrinth { files } => {
                modrinth_download_tasks(files, inst_dir, use_mirror)?
            }
            ModpackKind::CurseForge { files, .. } => {
                let file_ids: Vec<u32> = files.iter().map(|f| f.file_id).collect();
                let project_ids: Vec<u32> = files.iter().map(|f| f.project_id).collect();
                let file_map: std::collections::HashMap<u32, (u32, u32)> = files
                    .iter()
                    .map(|f| (f.file_id, (f.project_id, f.file_id)))
                    .collect();

                let api_client = reqwest::blocking::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(15))
                    .timeout(std::time::Duration::from_secs(60))
                    .user_agent("OAOI-Launcher/1.0")
                    .build()
                    .ok();
                let api_throttle = Arc::new(CurseForgeApiThrottle::default());

                let mut pid_class: std::collections::HashMap<u32, u64> =
                    std::collections::HashMap::new();
                if let Some(client) = &api_client {
                    let unique_pids: Vec<u32> = {
                        let mut s: std::collections::HashSet<u32> =
                            std::collections::HashSet::new();
                        project_ids
                            .iter()
                            .filter(|p| s.insert(**p))
                            .copied()
                            .collect()
                    };
                    eprintln!(
                        "[cf] 批量获取 {} 个项目 classId (POST /v1/mods)...",
                        unique_pids.len()
                    );
                    for chunk in unique_pids.chunks(50) {
                        ensure_modpack_not_cancelled(cancel_name)?;
                        let (classes, missing) = fetch_curseforge_project_class_ids(
                            client,
                            chunk,
                            use_mirror,
                            cancel_name,
                            &api_throttle,
                        )?;
                        pid_class.extend(classes);
                        if !missing.is_empty() {
                            eprintln!(
                                "[cf] {} 个项目缺少 classId，继续使用文件元数据分类",
                                missing.len()
                            );
                        }
                    }
                    eprintln!(
                        "[cf] 项目 classId 映射: {} 个 (6=Mod, 12=材质包, 6552=光影)",
                        pid_class.len()
                    );
                }

                eprintln!(
                    "[cf] 批量获取 {} 个文件信息 (POST /v1/mods/files)...",
                    file_ids.len()
                );

                let mut resolved: Vec<ModpackDownloadTask> = Vec::new();
                let mut unresolved: Vec<UnresolvedCurseForgeFile> = Vec::new();
                let mut identity_conflicts = HashSet::new();

                if let Some(client) = &api_client {
                    for chunk in file_ids.chunks(500) {
                        ensure_modpack_not_cancelled(cancel_name)?;
                        let requested: HashSet<u32> = chunk.iter().copied().collect();
                        let mut accepted = HashMap::new();
                        let result = fetch_curseforge_json_from_sources(
                            client, reqwest::Method::POST, "/v1/mods/files",
                            Some(serde_json::json!({ "fileIds": chunk })), use_mirror,
                            cancel_name, &api_throttle, CF_API_RETRY_ATTEMPTS, |json| {
                                ensure_modpack_not_cancelled(cancel_name)?;
                                merge_curseforge_batch_response(&json, &requested, &file_map, &pid_class,
                                    inst_dir, use_mirror, &mut accepted, &mut identity_conflicts)
                            },
                        );
                        if let Err(error) = result {
                            if is_cancel_related_error(&error) { return Err(error); }
                            eprintln!("[cf] 批量 API 部分或全部失败，剩余项目按文件重试: {error}");
                        }
                        if accepted.is_empty() {
                            append_failed_curseforge_batch_ids(chunk, &file_map, &mut unresolved);
                        } else {
                            let returned = accepted.keys().copied().collect();
                            append_missing_curseforge_file_ids(chunk, &returned, &file_map, &mut unresolved);
                            resolved.extend(chunk.iter().filter_map(|fid| accepted.remove(fid)));
                        }
                    }
                } else {
                    for f in files {
                        ensure_modpack_not_cancelled(cancel_name)?;
                        push_unresolved_curseforge_file(
                            &mut unresolved,
                            f.project_id,
                            f.file_id,
                            false,
                        );
                    }
                }

                eprintln!(
                    "[cf] 批量解析: {} 已解析, {} 需单独下载",
                    resolved.len(),
                    unresolved.len()
                );

                // 每个 API 来源独立冷却，剩余文件继续按用户选择的来源顺序逐个解析。
                resolved.extend(resolve_unresolved_curseforge_files(
                    api_client.as_ref(),
                    &unresolved,
                    &identity_conflicts,
                    &pid_class,
                    inst_dir,
                    cancel_name,
                    &api_throttle,
                    use_mirror,
                )?);

                resolved
            }
        };
    }
    let declared_download_size = validate_modpack_download_tasks(&tasks)?;
    let mut save_archives = collect_save_archives(&tasks, inst_dir);
    let unclassified_dir = inst_dir.join(CF_UNCLASSIFIED_DIR);
    let unclassified_archives = tasks
        .iter()
        .filter(|task| task.dest.starts_with(&unclassified_dir))
        .map(|task| task.dest.clone())
        .collect::<Vec<_>>();
    let curseforge_sources = tasks
        .iter()
        .filter_map(|task| Some((task.dest.clone(), task.curseforge_source.clone()?)))
        .collect();

    let mut category_totals: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for task in &tasks {
        let cat = classify_modpack_path(inst_dir, &task.dest).to_string();
        *category_totals.entry(cat).or_insert(0) += 1;
    }

    let categories: std::sync::Arc<std::collections::HashMap<String, CategoryCounter>> =
        std::sync::Arc::new(
            category_totals
                .iter()
                .map(|(k, &v)| {
                    (
                        k.clone(),
                        CategoryCounter {
                            done: AtomicUsize::new(0),
                            total: v,
                        },
                    )
                })
                .collect(),
        );

    let stage_names: std::collections::HashMap<&str, &str> = [
        ("mods", "Mod 文件"),
        ("resourcepacks", "材质包"),
        ("shaderpacks", "光影包"),
        ("config", "配置文件"),
        ("other", "其他文件"),
    ]
    .iter()
    .cloned()
    .collect();
    for (cat, counter) in categories.iter() {
        let cat_str = cat.as_str();
        let label = stage_names.get(cat_str).copied().unwrap_or(cat_str);
        eprintln!("[modpack] 分类: {} = {} 个文件", label, counter.total);
        emit_progress(
            app,
            display_name,
            cancel_name,
            cat,
            0,
            counter.total,
            &format!("{} 0/{}", label, counter.total),
        );
    }

    if crate::instance::is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string());
    }

    // 基础游戏和 Loader 使用用户选择的来源顺序，Mod 文件保留自己的候选源逻辑。
    let version_metadata = vanilla::fetch_vanilla_install_metadata(
        app,
        display_name,
        cancel_name,
        &meta.mc_version,
        use_mirror,
    )?;
    let reused_local_client = vanilla::prepare_modpack_game_client(
        game_dir,
        inst_dir,
        &inst_name,
        &meta.mc_version,
        &version_metadata,
        cancel_name,
        authorize_download,
    )?;
    let java_major = crate::instance::version_java_major(&version_metadata);
    let java_arch = crate::installer::selected_install_java_arch(java_path, java_mode);
    let (client_ready, client_status) = std::sync::mpsc::channel();
    let mut first_error = None;
    let mut vanilla_handle = {
        let app = app.clone();
        let display_name = display_name.to_string();
        let cancel_name = cancel_name.to_string();
        let version_name = inst_name.clone();
        let mc_version = meta.mc_version.clone();
        let game_dir = game_dir.to_path_buf();
        let inst_dir = inst_dir.to_path_buf();
        let http = http.clone();
        Some(std::thread::Builder::new().name("modpack-vanilla".into()).spawn(move || {
            vanilla::install_vanilla_with_task_names(
                &app,
                &display_name,
                &version_name,
                &cancel_name,
                &mc_version,
                version_metadata,
                &game_dir,
                &inst_dir,
                &http,
                use_mirror,
                reused_local_client,
                java_arch,
                client_ready,
            )
        }).map_err(|error| format!("启动基础游戏安装线程失败: {error}"))?)
    };

    let mut mod_download_handle = {
        let categories = categories.clone();
        let download_cancel_name = cancel_name.to_string();
        let download_instance_dir = inst_dir.to_path_buf();
        let worker = std::thread::Builder::new().name("modpack-files".into()).spawn(move || {
            download_modpack_tasks_with_engine(
                tasks,
                &download_instance_dir,
                categories,
                download_cancel_name,
                declared_download_size,
            )
        });
        accept_modpack_worker(worker, "整合包文件下载", cancel_name, &mut first_error)
    };

    let progress_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress_stop2 = progress_stop.clone();
    let progress_cats = categories.clone();
    let progress_app = app.clone();
    let progress_name = display_name.to_string();
    let progress_cancel_name = cancel_name.to_string();
    let progress_thread = if first_error.is_none() {
        let worker = std::thread::Builder::new().name("modpack-progress".into()).spawn(move || loop {
        if progress_stop2.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let mut all_done = true;
        for (cat, counter) in progress_cats.iter() {
            let finished = counter.done.load(std::sync::atomic::Ordering::Relaxed);
            emit_progress(
                &progress_app,
                &progress_name,
                &progress_cancel_name,
                cat,
                finished,
                counter.total,
                &format!("{}/{}", finished, counter.total),
            );
            if finished < counter.total {
                all_done = false;
            }
        }
        if all_done {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        });
        accept_modpack_worker(worker, "整合包进度汇报", cancel_name, &mut first_error)
    } else {
        None
    };

    let mut loader_handle = if first_error.is_some() || meta.loader_type == "vanilla" {
        None
    } else {
        let app = app.clone();
        let display_name = display_name.to_string();
        let loader_cancel_name = cancel_name.to_string();
        let version_name = inst_name.clone();
        let mc_version = meta.mc_version.clone();
        let loader_type = meta.loader_type.clone();
        let loader_version = meta.loader_version.clone();
        let game_dir_input = game_dir_input.to_string();
        let java_path = java_path.to_string();
        let game_dir = game_dir.to_path_buf();
        let inst_dir = inst_dir.to_path_buf();
        let http = http.clone();
        let worker = std::thread::Builder::new().name("modpack-loader".into()).spawn(move || {
            let cancel_name = loader_cancel_name;
            let resolve_processor_java = || crate::installer::resolve_loader_java_for_install(
                &app,
                &display_name,
                &mc_version,
                java_major,
                &game_dir_input,
                &loader_type,
                &java_path,
                java_mode,
                &cancel_name,
            );

            let mut loader_json = empty_loader_json();
            match loader_type.as_str() {
                "fabric" => fabric::install_fabric_with_cancel_name(
                    &app,
                    &display_name,
                    &cancel_name,
                    &mc_version,
                    &loader_version,
                    &game_dir,
                    &http,
                    use_mirror,
                    &mut loader_json,
                )?,
                "quilt" => quilt::install_quilt_with_cancel_name(
                    &app,
                    &display_name,
                    &cancel_name,
                    &mc_version,
                    &loader_version,
                    &game_dir,
                    &inst_dir,
                    &http,
                    use_mirror,
                    &mut loader_json,
                )?,
                "forge" => forge::install_forge_with_task_names(
                    &app,
                    &display_name,
                    &version_name,
                    &cancel_name,
                    &mc_version,
                    &loader_version,
                    &game_dir,
                    &inst_dir,
                    &http,
                    crate::installer::selected_install_java_arch(&java_path, java_mode),
                    resolve_processor_java,
                    use_mirror,
                    &mut loader_json,
                    &client_status,
                )?,
                "neoforge" => neoforge::install_neoforge_with_task_names(
                    &app,
                    &display_name,
                    &version_name,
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
        });
        accept_modpack_worker(worker, "整合包 Loader 安装", cancel_name, &mut first_error)
    };


    // 任一下载线失败时取消其余任务，等待线程退出后再清理。
    let mut vanilla_result: Option<Result<serde_json::Value, String>> = None;
    let mut mod_download_result: Option<Result<(), ModpackDownloadError>> = None;
    let mut loader_result: Option<Result<serde_json::Value, String>> = None;

    while vanilla_handle.is_some() || mod_download_handle.is_some() || loader_handle.is_some() {
        let mut progressed = false;

        if vanilla_handle
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
        {
            let handle = vanilla_handle.take().unwrap();
            let result = match handle.join() {
                Ok(result) => result,
                Err(_) => Err("基础游戏安装线程异常退出".to_string()),
            };
            if let Err(error) = &result {
                let _ = crate::instance::abort_install_task(cancel_name, error);
                if first_error.is_none() {
                    eprintln!("[modpack] 基础游戏阶段失败，取消其它下载: {}", error);
                    first_error = Some(error.clone());
                }
            }
            vanilla_result = Some(result);
            progressed = true;
        }

        if mod_download_handle
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
        {
            let handle = mod_download_handle.take().unwrap();
            let total_files: usize = categories.iter().map(|(_, c)| c.total).sum();
            let result = match handle.join() {
                Ok(result) => result,
                Err(_) => Err(ModpackDownloadError::new(
                    0,
                    total_files,
                    "整合包文件下载线程异常退出",
                )),
            };
            if let Err(error) = &result {
                let _ = crate::instance::abort_install_task(cancel_name, &error.message);
                if first_error.is_none() {
                    eprintln!(
                        "[modpack] 整合包文件下载阶段失败，取消其它下载: {}",
                        error.message
                    );
                    first_error = Some(error.message.clone());
                }
            }
            mod_download_result = Some(result);
            progressed = true;
        }

        if loader_handle
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
        {
            let handle = loader_handle.take().unwrap();
            let result = match handle.join() {
                Ok(result) => result,
                Err(_) => Err("Loader 安装线程异常退出".to_string()),
            };
            if let Err(error) = &result {
                let _ = crate::instance::abort_install_task(cancel_name, error);
                if first_error.is_none() {
                    eprintln!("[modpack] Loader 阶段失败，取消其它下载: {}", error);
                    first_error = Some(error.clone());
                }
            }
            loader_result = Some(result);
            progressed = true;
        }

        if !progressed {
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    }

    let stop_reason = crate::instance::install_stop_reason(cancel_name);
    let coordinated_abort = matches!(
        stop_reason,
        Some(crate::instance::InstallStopReason::Failed(_))
    );
    // 从共享状态恢复原始失败原因，区分用户取消。
    if stop_reason.is_some() {
        first_error = Some(crate::instance::install_stop_error(
            cancel_name,
            String::new(),
        ));
    }

    let vanilla_result =
        vanilla_result.unwrap_or_else(|| Err("基础游戏安装未返回结果".to_string()));
    let mod_download_result = mod_download_result.unwrap_or_else(|| {
        let total_files: usize = categories.iter().map(|(_, c)| c.total).sum();
        if crate::instance::is_cancelled(cancel_name) {
            Err(ModpackDownloadError::cancelled(total_files, "用户取消下载"))
        } else {
            Err(ModpackDownloadError::new(
                0,
                total_files,
                "整合包文件下载未返回结果",
            ))
        }
    });
    progress_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(thread) = progress_thread {
        let _ = thread.join();
    }

    for (cat, counter) in categories.iter() {
        let finished = counter.done.load(std::sync::atomic::Ordering::Relaxed);
        emit_progress(
            app,
            display_name,
            cancel_name,
            cat,
            finished,
            counter.total,
            &format!("{}/{}", finished, counter.total),
        );
    }

    let total_files: usize = categories.iter().map(|(_, c)| c.total).sum();
    let mod_download_error = mod_download_result.as_ref().err();
    let failed_count = mod_download_error
        .map(|error| error.failed_count)
        .unwrap_or(0);
    let log_total_files = mod_download_error
        .map(|error| error.total_files)
        .unwrap_or(total_files);
    if coordinated_abort
        && mod_download_error
            .map(|error| error.cancelled)
            .unwrap_or(false)
    {
        let ended_count: usize = categories
            .iter()
            .map(|(_, c)| c.done.load(Ordering::Relaxed))
            .sum();
        eprintln!(
            "[modpack] 阶段失败后已中止后台下载: 已结束={}, 总计={}",
            ended_count.min(log_total_files),
            log_total_files
        );
    } else if mod_download_error
        .map(|error| error.cancelled)
        .unwrap_or(false)
    {
        let ended_count: usize = categories
            .iter()
            .map(|(_, c)| c.done.load(Ordering::Relaxed))
            .sum();
        eprintln!(
            "[modpack] 下载已取消: 已结束={}, 总计={}",
            ended_count.min(log_total_files),
            log_total_files
        );
    } else {
        eprintln!(
            "[modpack] 下载完成: 成功={}, 失败={}, 总计={}",
            log_total_files.saturating_sub(failed_count),
            failed_count,
            log_total_files
        );
    }

    let mut ver_json = match vanilla_result {
        Ok(ver_json) => ver_json,
        Err(error) => return Err(first_error.clone().unwrap_or(error)),
    };
    if let Some(error) = first_error {
        return Err(error);
    }

    if let Some(result) = loader_result {
        let loader_json = result?;
        merge_loader_install_result(&mut ver_json, &loader_json)?;
    }
    if crate::instance::is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string());
    }

    if let Err(error) = mod_download_result {
        return Err(error.message);
    }
    let placements = place_unclassified_curseforge_archives(
        &unclassified_archives,
        inst_dir,
        cancel_name,
        crate::mod_analyzer::legacy_forge_accepts_zip(&meta.loader_type, &meta.mc_version),
    )?;
    let saves_dir = inst_dir.join("saves");
    save_archives.extend(placements.iter().filter_map(|(_, target)| {
        (target.parent() == Some(saves_dir.as_path())).then(|| target.clone())
    }));
    let relocated_paths = placements.into_iter().collect();
    // 同一次安装的所有存档与覆盖文件共用预算，不能通过拆分压缩包或目录重新计数。
    let mut extraction_budget = ModpackExtractionBudget::default();
    install_downloaded_save_archives(
        &save_archives,
        inst_dir,
        cancel_name,
        &mut extraction_budget,
    )?;

    for prefix in override_prefixes(&meta.kind) {
        extract_overrides_from_archive(
            archive,
            inst_dir,
            prefix,
            cancel_name,
            &mut extraction_budget,
        )?;
    }
    if crate::instance::is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string());
    }
    create_modpack_default_language(inst_dir)?;

    let mods_dir = inst_dir.join("mods");
    let mod_count = if mods_dir.exists() {
        std::fs::read_dir(&mods_dir)
            .map(|d| {
                d.filter(|e| {
                    e.as_ref()
                        .ok()
                        .map(|e| {
                            let name = e.file_name().to_string_lossy().to_lowercase();
                            name.ends_with(".jar") || name.ends_with(".zip")
                        })
                        .unwrap_or(false)
                })
                .count()
            })
            .unwrap_or(0)
    } else {
        0
    };
    let estimated_mb: u32 = if mod_count == 0 {
        2048
    } else if mod_count <= 50 {
        4096
    } else if mod_count <= 150 {
        6144
    } else if mod_count <= 250 {
        8192
    } else {
        10240
    };
    let pack_memory_mb = meta.recommended_memory_mb;
    let auto_memory_mb = if let Some(pack_mem) = pack_memory_mb {
        eprintln!("[modpack] 使用整合包内部内存值: {}MB", pack_mem);
        pack_mem
    } else {
        eprintln!(
            "[modpack] 整合包未指定内存，按 Mod 数量({})估算: {}MB",
            mod_count, estimated_mb
        );
        estimated_mb
    };
    if let Some(pack_mem) = pack_memory_mb {
        ver_json["packRecommendedMemory"] = serde_json::json!(pack_mem);
        ver_json["memorySource"] = serde_json::json!("pack");
    } else {
        ver_json["packRecommendedMemory"] = serde_json::Value::Null;
        ver_json["memorySource"] = serde_json::json!("mod_count");
    }
    ver_json["estimatedMemory"] = serde_json::json!(estimated_mb);
    ver_json["recommendedMemory"] = serde_json::json!(auto_memory_mb);
    ver_json["modCount"] = serde_json::json!(mod_count);
    eprintln!(
        "[modpack] Mod 数量: {}, 最终自动内存: {}MB",
        mod_count, auto_memory_mb
    );

    // 覆盖和 Loader 工作全部结束后，按官方元数据核对最终将交给启动器的客户端。
    vanilla::validate_installed_client(
        &crate::instance::version_jar_path(inst_dir, &inst_name),
        &ver_json,
        Some(cancel_name),
    )?;
    let installed_curseforge_sources = collect_installed_curseforge_sources(
        inst_dir,
        curseforge_sources,
        &relocated_paths,
        cancel_name,
    )?;

    // 先锁定提交结果，再发布配置，取消不能移除已公开实例。
    crate::instance::begin_install_commit(cancel_name)?;
    emit_progress(
        app,
        display_name,
        cancel_name,
        "committing",
        0,
        1,
        "正在提交整合包",
    );
    let source_warning = crate::mod_update::save_verified_curseforge_sources(
        game_dir,
        &inst_name,
        installed_curseforge_sources,
    ).err();
    strip_launcher_private_version_fields(&mut ver_json);
    crate::instance::commit_instance_install_version(inst_dir, &inst_name, &ver_json)
        .map_err(|error| format!("保存版本配置失败: {}", error))?;

    Ok(match source_warning {
        Some(error) => {
            eprintln!("[modpack] 保存 CurseForge 文件来源失败: {error}");
            format!("整合包 {inst_name} 安装成功（CurseForge 来源缓存保存失败: {error}）")
        }
        None => format!("整合包 {inst_name} 安装成功"),
    })
}

fn accept_modpack_worker<T>(
    worker: std::io::Result<std::thread::JoinHandle<T>>,
    stage: &str,
    cancel_name: &str,
    first_error: &mut Option<String>,
) -> Option<std::thread::JoinHandle<T>> {
    match worker {
        Ok(handle) => Some(handle),
        Err(error) => {
            let message = format!("启动{stage}线程失败: {error}");
            // 已启动的线程收到中止信号后仍由主循环逐一回收，再清理安装目录。
            let _ = crate::instance::abort_install_task(cancel_name, &message);
            first_error.get_or_insert(message);
            None
        }
    }
}

fn override_prefix(directory: &str) -> String {
    format!("{}/", directory.trim_end_matches('/'))
}

fn override_prefixes(kind: &ModpackKind) -> Vec<String> {
    match kind {
        ModpackKind::Modrinth { .. } => {
            vec!["overrides/".to_string(), "client-overrides/".to_string()]
        }
        ModpackKind::CurseForge { override_path, .. } => vec![override_prefix(override_path)],
    }
}

#[cfg(test)]
fn validate_override_destinations(
    zip_path: &Path,
    kind: &ModpackKind,
    inst_dir: &Path,
    cancel_name: &str,
) -> Result<(), String> {
    let file = std::fs::File::open(zip_path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    validate_modpack_archive_cancelable(&mut archive, cancel_name)?;
    validate_override_destinations_in_archive(&mut archive, kind, inst_dir, cancel_name)
}

fn validate_override_destinations_in_archive<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    kind: &ModpackKind,
    inst_dir: &Path,
    cancel_name: &str,
) -> Result<(), String> {
    let prefixes = override_prefixes(kind);
    for index in 0..archive.len() {
        ensure_modpack_not_cancelled(cancel_name)?;
        let entry = archive.by_index(index).map_err(|error| error.to_string())?;
        if let Some(relative) = override_relative_path(&entry, &prefixes) {
            modpack_payload_path(inst_dir, relative)?;
        }
    }
    Ok(())
}

fn override_relative_path<'a>(
    entry: &'a zip::read::ZipFile<'_>,
    prefixes: &[String],
) -> Option<&'a str> {
    if entry.is_dir() {
        return None;
    }
    prefixes
        .iter()
        .find_map(|prefix| entry.name().strip_prefix(prefix.as_str()))
        .filter(|relative| !relative.is_empty())
}

pub(super) fn validate_downloaded_overrides<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    kind: &ModpackKind,
    cancel_name: &str,
) -> Result<(), String> {
    let prefixes = override_prefixes(kind);
    let mut budget = ModpackExtractionBudget::default();
    for index in 0..archive.len() {
        ensure_modpack_not_cancelled(cancel_name)?;
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        let Some(relative) = override_relative_path(&entry, &prefixes) else {
            continue;
        };
        let name = entry.name().to_string();
        ensure_archive_path_is_not_launcher_state(relative)?;
        for component in Path::new(relative).components() {
            match component {
                std::path::Component::Normal(part) => {
                    #[cfg(windows)]
                    safe_path_name(&part.to_string_lossy(), "覆盖文件路径段")?;
                    #[cfg(not(windows))]
                    let _ = part;
                }
                std::path::Component::CurDir => {}
                _ => return Err(format!("非法覆盖文件路径: {}", name)),
            }
        }
        // 读完整个选中的条目触发 CRC 校验，共用安装阶段的实际展开大小限制。
        let declared_size = entry.size();
        let actual_size = copy_override_entry(
            &mut entry,
            &mut std::io::sink(),
            &name,
            cancel_name,
            &mut budget,
        )?;
        if actual_size != declared_size {
            return Err(format!("覆盖文件实际大小与声明不符: {}", name));
        }
    }
    Ok(())
}

#[cfg(test)]
fn extract_overrides_modrinth(
    zip_path: &std::path::Path,
    inst_dir: &std::path::Path,
    prefix: &str,
    cancel_name: &str,
    budget: &mut ModpackExtractionBudget,
) -> Result<(), String> {
    let file = std::fs::File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    validate_modpack_archive_cancelable(&mut archive, cancel_name)?;
    extract_overrides_from_archive(&mut archive, inst_dir, override_prefix(prefix), cancel_name, budget)
}

fn extract_overrides_from_archive<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    inst_dir: &Path,
    prefix: String,
    cancel_name: &str,
    budget: &mut ModpackExtractionBudget,
) -> Result<(), String> {
    // 清单、目标路径和覆盖文件始终读取同一份已打开的 ZIP。
    let prefixes = [prefix];
    for index in 0..archive.len() {
        ensure_modpack_not_cancelled(cancel_name)?;
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        if let Some(relative) = override_relative_path(&entry, &prefixes) {
            let destination = modpack_payload_path(inst_dir, relative)?;
            let name = entry.name().to_string();
            write_override_entry(&mut entry, &destination, &name, cancel_name, budget)?;
        }
    }
    Ok(())
}

struct OverrideTemporaryFile {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl OverrideTemporaryFile {
    fn create(parent: &Path) -> Result<Self, String> {
        for _ in 0..16 {
            let path = parent.join(format!(
                ".oaoi-overrides-{:032x}.tmp",
                rand::random::<u128>()
            ));
            crate::downloader::fs::ensure_managed_path_safe(&path)?;
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                    })
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("创建 overrides 临时文件失败: {}", error)),
            }
        }
        Err("无法分配 overrides 临时文件".to_string())
    }
}

impl Drop for OverrideTemporaryFile {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

fn write_override_entry<R: std::io::Read>(
    entry: &mut R,
    dest: &Path,
    name: &str,
    cancel_name: &str,
    budget: &mut ModpackExtractionBudget,
) -> Result<(), String> {
    crate::downloader::fs::ensure_managed_path_safe(dest)?;
    let parent = dest
        .parent()
        .ok_or_else(|| "overrides 目标缺少父目录".to_string())?;
    crate::downloader::fs::ensure_managed_path_safe(parent)?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    // 旧版资源可能与其他实例硬链接，应替换目录项并保留共享文件。
    let mut temporary = OverrideTemporaryFile::create(parent)?;
    let out = temporary.file.as_mut().unwrap();
    copy_override_entry(entry, out, name, cancel_name, budget)?;
    out.sync_all()
        .map_err(|e| format!("同步 overrides 临时文件失败: {}", e))?;
    drop(temporary.file.take());
    if crate::instance::is_cancelled(cancel_name) {
        return Err("用户取消安装".to_string());
    }
    crate::downloader::fs::ensure_managed_path_safe(&temporary.path)?;
    crate::downloader::fs::ensure_managed_path_safe(dest)?;
    std::fs::rename(&temporary.path, dest).map_err(|e| format!("替换 overrides 文件失败: {}", e))
}

fn copy_override_entry(
    entry: &mut impl std::io::Read,
    out: &mut impl std::io::Write,
    name: &str,
    cancel_name: &str,
    budget: &mut ModpackExtractionBudget,
) -> Result<u64, String> {
    let mut copied = 0u64;
    let mut buffer = [0u8; 128 * 1024];
    loop {
        if crate::instance::is_cancelled(cancel_name) {
            return Err("用户取消安装".to_string());
        }
        let read = entry
            .read(&mut buffer)
            .map_err(|e| format!("读取 overrides 失败: {}", e))?;
        if read == 0 {
            break;
        }
        copied = copied
            .checked_add(read as u64)
            .ok_or_else(|| "overrides 文件大小溢出".to_string())?;
        if copied > super::MAX_MODPACK_ENTRY_SIZE {
            return Err(format!("overrides 文件超过限制: {}", name));
        }
        budget.account_read(read as u64)?;
        std::io::Write::write_all(out, &buffer[..read])
            .map_err(|e| format!("写入 overrides 失败: {}", e))?;
    }
    Ok(copied)
}

#[cfg(test)]
fn extract_overrides_cf(
    zip_path: &std::path::Path,
    inst_dir: &std::path::Path,
    override_path: &str,
    cancel_name: &str,
    budget: &mut ModpackExtractionBudget,
) -> Result<(), String> {
    extract_overrides_modrinth(zip_path, inst_dir, override_path, cancel_name, budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn test_directory(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "oaoi-modpack-install-{}-{}-{}",
            label,
            std::process::id(),
            nonce
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_test_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        for (name, content) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap();
    }

    struct ExtractionBudgetFixture(PathBuf);

    impl ExtractionBudgetFixture {
        fn new() -> Self {
            Self(test_directory("actual-budget"))
        }

        fn forged_archive(&self, filename: &str, entries: &[(&str, &[u8])]) -> PathBuf {
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for (name, content) in entries {
                writer
                    .start_file(
                        *name,
                        zip::write::SimpleFileOptions::default()
                            .compression_method(zip::CompressionMethod::Deflated),
                    )
                    .unwrap();
                writer.write_all(content).unwrap();
            }
            let mut bytes = writer.finish().unwrap().into_inner();
            let central_entries = bytes
                .windows(4)
                .enumerate()
                .filter_map(|(index, magic)| (magic == b"PK\x01\x02").then_some(index))
                .collect::<Vec<_>>();
            assert_eq!(central_entries.len(), entries.len());
            for central in central_entries {
                let local =
                    u32::from_le_bytes(bytes[central + 42..central + 46].try_into().unwrap())
                        as usize;
                // 保留真实压缩数据和 CRC，只伪造大小声明；夹具每项只有几个字节。
                bytes[local + 22..local + 26].copy_from_slice(&1u32.to_le_bytes());
                bytes[central + 24..central + 28].copy_from_slice(&1u32.to_le_bytes());
            }
            let mut archive = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
            for index in 0..archive.len() {
                assert_eq!(archive.by_index(index).unwrap().size(), 1);
            }
            let path = self.0.join(filename);
            std::fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for ExtractionBudgetFixture {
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
                .starts_with("oaoi-modpack-install-actual-budget-"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn 整合包分类使用实例内的首级目录() {
        let instance = Path::new("mods/library/resourcepacks/instance");
        for (relative, expected) in [
            ("mOdS/sub/example.jar", "mods"),
            ("Resources/example.zip", "resourcepacks"),
            ("shaderPACKS/example.zip", "shaderpacks"),
            ("config/mods/settings.txt", "config"),
            ("download/shaders/cache.zip", "other"),
            ("mods", "other"),
        ] {
            assert_eq!(classify_modpack_path(instance, &instance.join(relative)), expected);
        }
        assert_eq!(classify_modpack_path(instance, Path::new("mods/outside.jar")), "other");
    }

    #[test]
    fn cf响应文件名按参数边界解析并优先采用utf8名称() {
        let url = reqwest::Url::parse("https://edge.forgecdn.net/files/1/234").unwrap();
        for header in [
            r#"attachment; filename="legacy;name.jar"; filename*=UTF-8'zh'%E6%A8%A1%E7%BB%84.jar"#,
            r#"attachment; FILENAME*=utf-8''%E6%A8%A1%E7%BB%84.jar; Filename="legacy.jar""#,
        ] {
            assert_eq!(response_file_name(&url, Some(header), "234").as_deref(), Some("模组.jar"));
        }
        let header = r#"attachment; filename="legacy;name.jar"; unrelated="x"; filename*=unknown''wrong.jar"#;
        assert_eq!(
            response_file_name(&url, Some(header), "234").as_deref(),
            Some("legacy;name.jar"),
        );
    }

    #[test]
    fn 下载清单和覆盖文件保留启动器管理的客户端目标() {
        let fixture = ExtractionBudgetFixture::new();
        let instance = fixture.0.join("整合包实例");
        std::fs::create_dir(&instance).unwrap();
        let client = crate::instance::version_jar_path(&instance, "整合包实例");
        std::fs::write(&client, b"existing client").unwrap();
        for relative in [
            "整合包实例.jar",
            "mods/整合包实例.jar",
            "config/settings.txt",
        ] {
            let file = super::super::MrpackFile {
                path: relative.to_string(),
                urls: vec!["https://cdn.modrinth.com/mod.jar".to_string()],
                sha1: "a".repeat(40),
                sha512: "b".repeat(128),
                file_size: 32,
            };
            assert_eq!(
                modrinth_download_tasks(&[file], &instance, false).is_ok(),
                relative.contains('/')
            );
        }
        let archive = fixture.0.join("client-target.zip");
        write_test_zip(&archive, &[("overrides/整合包实例.jar", b"different data")]);
        let modrinth = ModpackKind::Modrinth { files: Vec::new() };
        assert!(
            validate_override_destinations(&archive, &modrinth, &instance, "client-target")
                .is_err()
        );
        assert_eq!(std::fs::read(&client).unwrap(), b"existing client");
    }

    #[test]
    fn overrides覆盖硬链接不修改公共缓存或其他实例() {
        let fixture = ExtractionBudgetFixture::new();
        let source = fixture.0.join("asset-object");
        let other_instance = fixture.0.join("other-instance-asset");
        std::fs::write(&source, b"original-resource").unwrap();
        std::fs::hard_link(&source, &other_instance).unwrap();
        let archive = fixture.0.join("overrides.zip");
        write_test_zip(
            &archive,
            &[
                ("overrides/resources/icons/icon.png", b"pack-resource"),
                (
                    "client-overrides/resources/icons/icon.png",
                    b"client-resource",
                ),
                ("overrides/config/new.txt", b"new-file"),
            ],
        );
        for curseforge in [false, true] {
            let instance = fixture.0.join(format!("instance-{curseforge}"));
            let target = instance.join("resources/icons/icon.png");
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::hard_link(&source, &target).unwrap();
            let mut budget = ModpackExtractionBudget::default();
            if curseforge {
                let kind = ModpackKind::CurseForge {
                    files: Vec::new(),
                    override_path: "overrides/".to_string(),
                };
                assert_eq!(override_prefixes(&kind), ["overrides/"]);
                validate_override_destinations(&archive, &kind, &instance, "hardlink-test").unwrap();
                extract_overrides_cf(
                    &archive,
                    &instance,
                    "overrides/",
                    "hardlink-test",
                    &mut budget,
                )
                .unwrap();
            } else {
                extract_overrides_modrinth(
                    &archive,
                    &instance,
                    "overrides",
                    "hardlink-test",
                    &mut budget,
                )
                .unwrap();
            }
            assert_eq!(std::fs::read(&target).unwrap(), b"pack-resource");
            assert_eq!(
                std::fs::read(instance.join("config/new.txt")).unwrap(),
                b"new-file"
            );
            if !curseforge {
                extract_overrides_modrinth(
                    &archive,
                    &instance,
                    "client-overrides",
                    "hardlink-test",
                    &mut budget,
                )
                .unwrap();
                assert_eq!(std::fs::read(&target).unwrap(), b"client-resource");
            }
            assert_eq!(std::fs::read(&source).unwrap(), b"original-resource");
            assert_eq!(
                std::fs::read(&other_instance).unwrap(),
                b"original-resource"
            );
            assert_eq!(
                std::fs::read_dir(target.parent().unwrap()).unwrap().count(),
                1
            );
        }
    }

    #[test]
    fn overrides预算失败保留原硬链接且清理临时文件() {
        let fixture = ExtractionBudgetFixture::new();
        let source = fixture.0.join("asset-object");
        std::fs::write(&source, b"original-resource").unwrap();
        let instance = fixture.0.join("instance");
        std::fs::create_dir_all(&instance).unwrap();
        let target = instance.join("resource.txt");
        std::fs::hard_link(&source, &target).unwrap();
        let archive = fixture.0.join("overrides.zip");
        write_test_zip(&archive, &[("overrides/resource.txt", b"replacement")]);
        let mut budget = ModpackExtractionBudget {
            limit: 1,
            ..Default::default()
        };
        let error = extract_overrides_modrinth(
            &archive,
            &instance,
            "overrides",
            "budget-preserve-test",
            &mut budget,
        )
        .unwrap_err();
        assert!(error.contains("实际总展开大小超过限制"));
        assert_eq!(std::fs::read(&target).unwrap(), b"original-resource");
        assert_eq!(std::fs::read(&source).unwrap(), b"original-resource");
        assert_eq!(std::fs::read_dir(&instance).unwrap().count(), 1);
    }

    #[test]
    fn overrides读取失败或提交前取消保留原文件且清理临时文件() {
        struct InterruptedReader {
            contents: Cursor<Vec<u8>>,
            cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
        }
        impl std::io::Read for InterruptedReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let read = std::io::Read::read(&mut self.contents, buffer)?;
                if read != 0 {
                    return Ok(read);
                }
                if let Some(flag) = &self.cancel {
                    flag.store(true, Ordering::Relaxed);
                    Ok(0)
                } else {
                    Err(std::io::Error::other("模拟压缩包读取失败"))
                }
            }
        }
        let fixture = ExtractionBudgetFixture::new();
        for cancel in [false, true] {
            let instance = fixture.0.join(format!("instance-{cancel}"));
            std::fs::create_dir_all(&instance).unwrap();
            let target = instance.join("resource.txt");
            std::fs::write(&target, b"original-resource").unwrap();
            let task = format!("override-interruption-{:032x}", rand::random::<u128>());
            let flag = crate::instance::try_register_cancel(&task).unwrap();
            let mut reader = InterruptedReader {
                contents: Cursor::new(b"replacement".to_vec()),
                cancel: cancel.then_some(flag),
            };
            let result = write_override_entry(
                &mut reader,
                &target,
                "resource.txt",
                &task,
                &mut ModpackExtractionBudget::default(),
            );
            crate::instance::unregister_cancel(&task);
            let error = result.unwrap_err();
            assert!(error.contains(if cancel {
                "用户取消安装"
            } else {
                "读取 overrides 失败"
            }));
            assert_eq!(std::fs::read(&target).unwrap(), b"original-resource");
            assert_eq!(std::fs::read_dir(&instance).unwrap().count(), 1);
        }
    }

    #[test]
    fn overrides替换失败保留目标目录且清理临时文件() {
        let fixture = ExtractionBudgetFixture::new();
        let instance = fixture.0.join("instance");
        let target = instance.join("resource.txt");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("original.txt"), b"original").unwrap();
        let error = write_override_entry(
            &mut Cursor::new(b"replacement"),
            &target,
            "resource.txt",
            "replace-failure-test",
            &mut ModpackExtractionBudget::default(),
        )
        .unwrap_err();
        assert!(error.contains("替换 overrides 文件失败"));
        assert_eq!(
            std::fs::read(target.join("original.txt")).unwrap(),
            b"original"
        );
        assert_eq!(std::fs::read_dir(&instance).unwrap().count(), 1);
    }

    #[test]
    fn 实际解压预算拒绝伪造大小且恰好边界可写入() {
        let fixture = ExtractionBudgetFixture::new();
        let archive = fixture.forged_archive(
            "overrides.zip",
            &[("overrides/a.txt", b"aaaa"), ("overrides/b.txt", b"bbbb")],
        );
        for curseforge in [false, true] {
            for limit in [7, 8] {
                let instance = fixture.0.join(format!("instance-{curseforge}-{limit}"));
                let mut budget = ModpackExtractionBudget {
                    limit,
                    ..Default::default()
                };
                let result = if curseforge {
                    extract_overrides_cf(
                        &archive,
                        &instance,
                        "overrides",
                        "budget-test",
                        &mut budget,
                    )
                } else {
                    extract_overrides_modrinth(
                        &archive,
                        &instance,
                        "overrides",
                        "budget-test",
                        &mut budget,
                    )
                };
                assert_eq!(std::fs::read(instance.join("a.txt")).unwrap(), b"aaaa");
                if limit == 8 {
                    result.unwrap();
                    assert_eq!(budget.extracted, 8);
                    assert_eq!(std::fs::read(instance.join("b.txt")).unwrap(), b"bbbb");
                } else {
                    assert!(result.unwrap_err().contains("实际总展开大小超过限制"));
                    assert_eq!(budget.extracted, 4);
                    assert!(!instance.join("b.txt").exists());
                }
            }
        }
    }

    #[test]
    fn 实际解压预算跨多个存档累计且超限清理临时世界() {
        let fixture = ExtractionBudgetFixture::new();
        let instance = fixture.0.join("instance");
        let first = fixture.forged_archive("first.zip", &[("level.dat", b"aaa")]);
        let second = fixture.forged_archive("second.zip", &[("level.dat", b"bbbb")]);
        let mut budget = ModpackExtractionBudget {
            limit: 6,
            ..Default::default()
        };
        let error = install_downloaded_save_archives(
            &[first.clone(), second.clone()],
            &instance,
            "budget-test",
            &mut budget,
        )
        .unwrap_err();
        assert!(error.contains("实际总展开大小超过限制"));
        assert_eq!(budget.extracted, 3);
        assert!(!first.exists());
        assert!(second.exists());
        let saves = instance.join("saves");
        assert_eq!(
            std::fs::read(saves.join("first/level.dat")).unwrap(),
            b"aaa"
        );
        assert!(!saves.join("second").exists());
        assert!(!std::fs::read_dir(&saves).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".oaoi-world-")
        }));
    }

    #[test]
    fn 实际解压预算跨存档和两种覆盖目录共享() {
        let fixture = ExtractionBudgetFixture::new();
        let overrides = fixture.forged_archive(
            "overrides.zip",
            &[
                ("overrides/common.txt", b"bbb"),
                ("client-overrides/client.txt", b"ccc"),
            ],
        );
        for limit in [8, 9] {
            let instance = fixture.0.join(format!("instance-{limit}"));
            let world =
                fixture.forged_archive(&format!("world-{limit}.zip"), &[("level.dat", b"aaa")]);
            let mut budget = ModpackExtractionBudget {
                limit,
                ..Default::default()
            };
            install_downloaded_save_archives(&[world], &instance, "budget-test", &mut budget)
                .unwrap();
            extract_overrides_modrinth(
                &overrides,
                &instance,
                "overrides",
                "budget-test",
                &mut budget,
            )
            .unwrap();
            assert_eq!(budget.extracted, 6);
            let result = extract_overrides_modrinth(
                &overrides,
                &instance,
                "client-overrides",
                "budget-test",
                &mut budget,
            );
            if limit == 9 {
                result.unwrap();
                assert_eq!(budget.extracted, 9);
                assert_eq!(std::fs::read(instance.join("client.txt")).unwrap(), b"ccc");
            } else {
                assert!(result.unwrap_err().contains("实际总展开大小超过限制"));
                assert_eq!(budget.extracted, 6);
                assert!(!instance.join("client.txt").exists());
            }
        }
    }

    #[test]
    fn 实际解压预算取消后不读取下一阶段也不消耗预算() {
        let fixture = ExtractionBudgetFixture::new();
        let archive = fixture.forged_archive(
            "overrides.zip",
            &[
                ("overrides/common.txt", b"aaa"),
                ("client-overrides/client.txt", b"bbb"),
            ],
        );
        let world = fixture.forged_archive("world.zip", &[("level.dat", b"ccc")]);
        let instance = fixture.0.join("instance");
        let task = format!("actual-budget-cancel-{:016x}", rand::random::<u64>());
        let flag = crate::instance::try_register_cancel(&task).unwrap();
        let mut budget = ModpackExtractionBudget::default();
        extract_overrides_modrinth(&archive, &instance, "overrides", &task, &mut budget).unwrap();
        flag.store(true, Ordering::Relaxed);
        let overrides_result =
            extract_overrides_modrinth(&archive, &instance, "client-overrides", &task, &mut budget);
        let world_result =
            install_downloaded_save_archives(&[world.clone()], &instance, &task, &mut budget);
        crate::instance::unregister_cancel(&task);
        assert_eq!(overrides_result.unwrap_err(), "用户取消安装");
        assert_eq!(world_result.unwrap_err(), "用户取消安装");
        assert_eq!(budget.extracted, 3);
        assert!(!instance.join("client.txt").exists());
        assert!(!instance.join("saves").exists());
        assert!(world.exists());
    }

    fn parse_test_mrpack_files(
        sizes: &[Option<serde_json::Value>],
    ) -> Result<Vec<super::super::MrpackFile>, String> {
        let root = test_directory("mrpack-size");
        let archive = root.join("test.mrpack");
        let files = sizes
            .iter()
            .enumerate()
            .map(|(index, size)| {
                let mut file = serde_json::json!({
                    "path": format!("mods/test-{}.jar", index),
                    "downloads": ["https://cdn.modrinth.com/mod.jar"],
                    "hashes": {"sha1": "a".repeat(40), "sha512": "b".repeat(128)},
                });
                if let Some(size) = size {
                    file["fileSize"] = size.clone();
                }
                file
            })
            .collect::<Vec<_>>();
        let manifest = serde_json::to_vec(&serde_json::json!({
            "name": "测试整合包",
            "dependencies": {"minecraft": "1.21.1"},
            "files": files,
        }))
        .unwrap();
        write_test_zip(&archive, &[("modrinth.index.json", &manifest)]);
        let result = super::super::detect_modpack(&archive, "mrpack-size-test").map(|meta| {
            let ModpackKind::Modrinth { files } = meta.kind else {
                panic!("测试包必须识别为 Modrinth");
            };
            files
        });
        let resolved = root.canonicalize().unwrap();
        assert_eq!(
            resolved.parent(),
            Some(std::env::temp_dir().canonicalize().unwrap().as_path())
        );
        std::fs::remove_dir_all(resolved).unwrap();
        result
    }

    #[test]
    fn mrpack拒绝缺失零值和非整数文件大小() {
        for size in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!(0)),
            Some(serde_json::json!(-1)),
            Some(serde_json::json!(1.5)),
            Some(serde_json::json!("32")),
        ] {
            let error = match parse_test_mrpack_files(&[size]) {
                Err(error) => error,
                Ok(_) => panic!("无效 fileSize 不应通过清单解析"),
            };
            assert!(error.contains("第 1 项 fileSize"));
            assert!(error.contains("大于 0 的整数"));
        }
    }

    #[test]
    fn mrpack清单大小传入下载请求并拒绝超限体积() {
        let files = parse_test_mrpack_files(&[Some(serde_json::json!(32))]).unwrap();
        let root = std::env::temp_dir().join("oaoi-mrpack-size-target");
        let tasks = modrinth_download_tasks(&files, &root, false).unwrap();
        validate_modpack_download_tasks(&tasks).unwrap();
        let request = build_download_request(0, &tasks[0]);
        assert_eq!(request.expected_size, Some(32));
        assert_eq!(request.expected_sha1, Some("a".repeat(40)));
        assert_eq!(request.expected_sha512, Some("b".repeat(128)));

        let files = parse_test_mrpack_files(&[Some(serde_json::json!(MAX_MODPACK_ENTRY_SIZE + 1))])
            .unwrap();
        let tasks = modrinth_download_tasks(&files, &root, false).unwrap();
        assert!(validate_modpack_download_tasks(&tasks)
            .unwrap_err()
            .contains("单个下载文件超过限制"));

        let size = Some(serde_json::json!(MAX_MODPACK_ENTRY_SIZE));
        let files = parse_test_mrpack_files(&vec![size; 17]).unwrap();
        let tasks = modrinth_download_tasks(&files, &root, false).unwrap();
        validate_modpack_download_tasks(&tasks[..16]).unwrap();
        assert!(validate_modpack_download_tasks(&tasks)
            .unwrap_err()
            .contains("下载总大小超过限制"));
    }

    #[test]
    fn mrpack下载地址独立于清单摘要校验并保留镜像顺序() {
        let mut files = parse_test_mrpack_files(&[Some(serde_json::json!(32))]).unwrap();
        let root = std::env::temp_dir().join("oaoi-mrpack-download-source");
        files[0].urls = vec!["https://unverified.invalid/mod.jar".to_string()];
        assert!(modrinth_download_tasks(&files, &root, false).is_err());

        files[0].urls.push("https://cdn.modrinth.com/mod.jar".to_string());
        let tasks = modrinth_download_tasks(&files, &root, true).unwrap();
        assert!(tasks[0].restrict_modpack_sources);
        assert_eq!(
            tasks[0].urls,
            ["https://mod.mcimirror.top/mod.jar", "https://cdn.modrinth.com/mod.jar"]
        );
    }

    #[test]
    fn curseforge盲猜响应拒绝错误页面并保留大小校验() {
        let response = CancelableProbeResponse {
            status: reqwest::StatusCode::OK,
            final_url: reqwest::Url::parse("https://cdn.example.test/mod.jar").unwrap(),
            content_disposition: None,
            content_type: Some("text/html; charset=utf-8".to_string()),
            content_length: Some(12),
        };
        assert!(validate_curseforge_blind_response(&response, "mod.jar")
            .unwrap_err()
            .contains("错误页面"));

        let response = CancelableProbeResponse {
            content_type: Some("application/java-archive".to_string()),
            content_length: Some(42),
            ..response
        };
        assert_eq!(
            validate_curseforge_blind_response(&response, "mod.jar").unwrap(),
            42
        );
    }

    #[test]
    fn 整合包任务限制地址数量和总大小() {
        let task = ModpackDownloadTask {
            urls: vec!["https://example.test/mod.jar".to_string()],
            dest: PathBuf::from("mods/mod.jar"),
            sha1: None,
            sha512: None,
            expected_size: Some(32),
            restrict_modpack_sources: false,
            curseforge_source: None,
        };
        assert!(validate_modpack_download_tasks(&[task]).is_ok());

        let oversized = ModpackDownloadTask {
            urls: vec!["x".repeat(MAX_MODPACK_URL_LENGTH + 1)],
            dest: PathBuf::from("mods/mod.jar"),
            sha1: None,
            sha512: None,
            expected_size: Some(1),
            restrict_modpack_sources: false,
            curseforge_source: None,
        };
        assert!(validate_modpack_download_tasks(&[oversized]).is_err());
    }

    #[test]
    fn curseforge_cdn_parts_support_any_file_id_length() {
        assert_eq!(
            curseforge_cdn_parts(999),
            ("0".to_string(), "999".to_string())
        );
        assert_eq!(
            curseforge_cdn_parts(1_000),
            ("1".to_string(), "0".to_string())
        );
        assert_eq!(
            curseforge_cdn_parts(1_234_567),
            ("1234".to_string(), "567".to_string())
        );
        assert_eq!(
            curseforge_cdn_parts(12_345_678),
            ("12345".to_string(), "678".to_string())
        );
    }

    #[test]
    fn 批量文件来源保留已验证条目并从下一来源补齐归属冲突() {
        let requested = HashSet::from([10, 20]);
        let mapping = HashMap::from([(10, (1,10)), (20, (2,20))]);
        let classes = HashMap::new();
        let mut accepted = HashMap::new();
        let mut conflicts = HashSet::new();
        let mirror = serde_json::json!({"data":[
            {"id":10, "modId":1, "fileName":"one.jar"}, {"id":20, "modId":9, "fileName":"wrong.jar"}]});
        assert!(merge_curseforge_batch_response(&mirror, &requested, &mapping, &classes, Path::new("."),
            true, &mut accepted, &mut conflicts).is_err());
        assert_eq!(accepted.len(), 1);
        assert!(conflicts.contains(&20));
        let official = serde_json::json!({"data":[{"id":20, "modId":2, "fileName":"two.jar"}]});
        merge_curseforge_batch_response(&official, &requested, &mapping, &classes, Path::new("."),
            true, &mut accepted, &mut conflicts).unwrap();
        assert!(accepted[&20].dest.ends_with("two.jar"));
        assert!(accepted.values().all(|file| file.urls.iter().all(|url| url.contains(".forgecdn.net/"))));
    }

    #[test]
    fn curseforge文件身份区分归属明确不符和信息缺失() {
        for (item, expected) in [
            (serde_json::json!({"id":123,"modId":42}), Ok(true)),
            (serde_json::json!({"id":123}), Ok(false)),
            (serde_json::json!({"id":123,"modId":43}), Err(())),
            (serde_json::json!({"id":124,"modId":42}), Err(())),
        ] {
            assert_eq!(
                curseforge_file_has_expected_identity(&item, 42, 123).map_err(|_| ()),
                expected
            );
        }
    }

    #[test]
    fn missing_curseforge_batch_ids_become_unresolved() {
        let requested = [10, 20, 20, 30];
        let returned = HashSet::from([10, 30]);
        let file_map = HashMap::from([(10, (1, 10)), (20, (2, 20)), (30, (3, 30))]);
        let mut unresolved = Vec::new();

        append_missing_curseforge_file_ids(&requested, &returned, &file_map, &mut unresolved);

        assert_eq!(
            unresolved,
            vec![UnresolvedCurseForgeFile {
                project_id: 2,
                file_id: 20,
                try_individual_api: true,
            }]
        );
    }

    #[test]
    fn failed_batch_entries_request_individual_api_and_are_deduplicated() {
        let file_map = HashMap::from([(10, (1, 10))]);
        let mut unresolved = Vec::new();
        append_failed_curseforge_batch_ids(&[10, 10], &file_map, &mut unresolved);
        assert_eq!(unresolved.len(), 1);
        assert!(unresolved[0].try_individual_api);
    }

    #[test]
    fn curseforge_cooldown_uses_real_http_status_only() {
        assert!(curseforge_api_requires_cooldown(
            "HTTP 请求失败: HTTP status client error (429 Too Many Requests) for url"
        ));
        assert!(curseforge_api_requires_cooldown(
            "HTTP 请求失败: HTTP status server error (503 Service Unavailable) for url"
        ));
        assert!(!curseforge_api_requires_cooldown(
            "HTTP 请求失败: HTTP status client error (404 Not Found) for url (https://example.test/files/500/502/file.jar)"
        ));
        assert!(!curseforge_api_requires_cooldown("HTTP 404 Not Found"));
        assert!(!curseforge_api_requires_cooldown(
            "request timed out for url (https://example.test/files/429/file.jar)"
        ));
        assert_eq!(CF_FALLBACK_CONCURRENCY, 4);
    }

    #[test]
    fn curseforge_cooldown_is_isolated_by_api_source() {
        let throttle = CurseForgeApiThrottle::default();
        let official = "https://api.curseforge.com/v1/mods/files";
        let mirror = "https://mod.mcimirror.top/curseforge/v1/mods/files";
        throttle.record_failure(official, "HTTP status client error (429 Too Many Requests)");
        let cooldown = throttle.cooldown_until.lock().unwrap();
        assert!(cooldown.contains_key("api.curseforge.com"));
        assert!(!cooldown.contains_key("mod.mcimirror.top"));
        drop(cooldown);

        let (ready, cooling) = split_curseforge_api_urls_by_cooldown(
            &[official.to_string(), mirror.to_string()],
            &throttle,
        );
        assert_eq!(ready, vec![mirror.to_string()]);
        assert_eq!(cooling.len(), 1);
        assert_eq!(cooling[0].0, official);
    }

    #[test]
    fn partial_project_class_response_is_completed_by_next_source() {
        let mut pending = HashSet::from([10, 20, 30]);
        let mut classes = HashMap::new();
        let official = serde_json::json!({
            "data": [
                { "id": 10, "classId": 6 },
                { "id": 99, "classId": 12 }
            ]
        });
        let mirror = serde_json::json!({
            "data": [
                { "id": 20, "classId": 12 },
                { "id": 30, "classId": 6552 }
            ]
        });

        assert_eq!(
            merge_curseforge_project_class_ids(&official, &mut pending, &mut classes),
            1
        );
        assert_eq!(pending, HashSet::from([20, 30]));
        assert_eq!(
            merge_curseforge_project_class_ids(&mirror, &mut pending, &mut classes),
            2
        );
        assert!(pending.is_empty());
        assert_eq!(classes.get(&10), Some(&6));
        assert_eq!(classes.get(&20), Some(&12));
        assert_eq!(classes.get(&30), Some(&6552));
    }

    #[test]
    fn curseforge未知分类按光影与嵌套存档内容选择目录() {
        let fixture = ExtractionBudgetFixture::new();
        let root = &fixture.0;
        let mut archives = Vec::new();
        for (id, entry) in [(1, "shaders/composite.vsh"), (2, "release/world/level.dat")] {
            let (dir, _) =
                curseforge_target_dir(None, &serde_json::json!({}), "sample.zip", id, root);
            std::fs::create_dir_all(&dir).unwrap();
            let download = dir.join("sample.zip");
            write_test_zip(&download, &[(entry, b"sample")]);
            archives.push(download);
        }
        let placements =
            place_unclassified_curseforge_archives(&archives, root, "archive-type-test", false)
                .unwrap();
        assert!(root.join("shaderpacks/sample.zip").is_file());
        assert_eq!(
            placements,
            [
                (archives[0].clone(), root.join("shaderpacks/sample.zip")),
                (archives[1].clone(), root.join("saves/sample.zip")),
            ]
        );
        assert!(root.join("saves/sample.zip").is_file());
        assert!(!root.join("resourcepacks").exists());
        assert!(!root.join(CF_UNCLASSIFIED_DIR).exists());
    }

    #[test]
    fn 整合包只保存归类完成且内容仍匹配的curseforge来源() {
        let fixture = ExtractionBudgetFixture::new();
        let mut candidates = Vec::new();
        let mut placements = HashMap::new();
        for (id, directory) in [(1, "mods"), (2, "resourcepacks"), (3, "shaderpacks")] {
            let file_name = format!("{id}.zip");
            let final_path = fixture.0.join(directory).join(&file_name);
            std::fs::create_dir_all(final_path.parent().unwrap()).unwrap();
            write_test_zip(&final_path, &[("original.txt", b"official")]);
            let sha1 = crate::downloader::fs::hash_file_sha1(&final_path).unwrap();
            let source = CurseForgeFileSource::from_platform_file(
                &serde_json::json!({
                    "modId": 42, "id": id, "fileName": file_name,
                    "hashes": [{ "algo": 1, "value": sha1 }],
                }),
                42,
                id,
                None,
            )
            .unwrap();
            let download_path = fixture
                .0
                .join(CF_UNCLASSIFIED_DIR)
                .join(id.to_string())
                .join(file_name);
            placements.insert(download_path.clone(), final_path.clone());
            candidates.push((download_path, source));
            if id == 2 {
                write_test_zip(&final_path, &[("original.txt", b"override")]);
            }
        }
        let sources = collect_installed_curseforge_sources(
            &fixture.0,
            candidates,
            &placements,
            "test-final-sources",
        )
        .unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].0, "mods/1.zip");
        assert_eq!(sources[1].0, "shaderpacks/3.zip");
        assert_eq!(sources[1].1.file_id, 3);
    }

    #[test]
    fn 整合包保留已有语言和旧版options字节() {
        let fixture = ExtractionBudgetFixture::new();
        let path = fixture.0.join("options.txt");
        for original in [
            b"lang:en_us\n".as_slice(),
            b"\xef\xbb\xbflang:en_us\n",
            b"lang:en_us\nkey:\xff",
        ] {
            std::fs::write(&path, original).unwrap();
            create_modpack_default_language(&fixture.0).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
        std::fs::write(&path, b"sound:1.0\n").unwrap();
        create_modpack_default_language(&fixture.0).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"sound:1.0\nlang:zh_cn\n");
    }

    #[test]
    fn known_class_id_keeps_zip_target_directory() {
        let root = test_directory("class-target");
        let item = serde_json::json!({});
        let (resourcepacks, _) = curseforge_target_dir(Some(12), &item, "pack.zip", 1, &root);
        let (shaderpacks, _) = curseforge_target_dir(Some(6552), &item, "pack.zip", 2, &root);
        let (saves, _) = curseforge_target_dir(Some(17), &item, "pack.zip", 3, &root);

        assert_eq!(resourcepacks, root.join("resourcepacks"));
        assert_eq!(shaderpacks, root.join("shaderpacks"));
        assert_eq!(saves, root.join("saves"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn curseforge_sources_follow_selected_order() {
        let official_api = format!("{CF_OFFICIAL_API_BASE}/v1/mods/files");
        let mirror_api = format!("{CF_MIRROR_API_BASE}/v1/mods/files");
        assert_eq!(
            curseforge_api_urls("/v1/mods/files", false),
            [official_api.clone(), mirror_api.clone()]
        );
        assert_eq!(
            curseforge_api_urls("/v1/mods/files", true),
            [mirror_api, official_api]
        );

        let official_file = "https://edge.forgecdn.net/files/1234/567/example.jar".to_string();
        let mirror_file = "https://mod.mcimirror.top/files/1234/567/example.jar".to_string();
        let official_first = ordered_mod_download_urls(vec![official_file.clone()], false, true);
        assert_eq!(
            official_first,
            vec![official_file.clone(), mirror_file.clone()]
        );
        let mirror_first = ordered_mod_download_urls(vec![official_file.clone()], true, true);
        assert_eq!(mirror_first, vec![mirror_file, official_file]);
    }

    #[test]
    fn save_zip_becomes_world_directory_without_touching_regular_files() {
        let root = test_directory("save-world");
        let saves_dir = root.join("saves");
        std::fs::create_dir_all(&saves_dir).unwrap();
        let regular_file = saves_dir.join("servers.dat");
        std::fs::write(&regular_file, b"keep").unwrap();
        let archive_path = saves_dir.join("My World.zip");
        write_test_zip(
            &archive_path,
            &[
                ("wrapper/LEVEL.DAT", b"level"),
                ("wrapper/region/r.0.0.mca", b"region"),
                ("outside.txt", b"ignore"),
            ],
        );

        let outcome = install_save_archive(
            &archive_path,
            &saves_dir,
            "save-test",
            &mut ModpackExtractionBudget::default(),
        )
        .unwrap();
        let SaveArchiveInstallOutcome::Installed(worlds) = outcome else {
            panic!("单世界 ZIP 应安装为世界目录");
        };
        assert_eq!(worlds, vec![saves_dir.join("My World")]);
        assert!(!archive_path.exists());
        assert_eq!(std::fs::read(&regular_file).unwrap(), b"keep");
        assert_eq!(
            std::fs::read(saves_dir.join("My World").join("level.dat")).unwrap(),
            b"level"
        );
        assert!(saves_dir
            .join("My World")
            .join("region")
            .join("r.0.0.mca")
            .exists());
        assert!(!saves_dir.join("My World").join("outside.txt").exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn non_world_zip_is_kept_as_regular_file() {
        let root = test_directory("save-regular");
        let saves_dir = root.join("saves");
        std::fs::create_dir_all(&saves_dir).unwrap();
        let archive_path = saves_dir.join("notes.zip");
        write_test_zip(&archive_path, &[("readme.txt", b"plain")]);

        assert_eq!(
            install_save_archive(
                &archive_path,
                &saves_dir,
                "save-test",
                &mut ModpackExtractionBudget::default(),
            )
            .unwrap(),
            SaveArchiveInstallOutcome::NotWorld
        );
        assert!(archive_path.exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 缺少普通且非空的世界元数据时保留原压缩包() {
        let fixture = ExtractionBudgetFixture::new();
        let saves = fixture.0.join("saves");
        std::fs::create_dir(&saves).unwrap();
        let archive = saves.join("world-directory.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        writer.add_directory("world/level.dat/", zip::write::SimpleFileOptions::default()).unwrap();
        drop(writer.finish().unwrap());
        let mut budget = ModpackExtractionBudget::default();
        assert_eq!(
            install_save_archive(&archive, &saves, "save-test", &mut budget).unwrap(),
            SaveArchiveInstallOutcome::NotWorld,
        );
        assert!(archive.exists());
        assert!(!saves.join("world-directory").exists());

        let archive = saves.join("world-empty.zip");
        write_test_zip(&archive, &[("world/level.dat", b"")]);
        let error = install_save_archive(&archive, &saves, "save-test", &mut budget).unwrap_err();
        assert!(error.contains("level.dat"));
        assert!(archive.exists());
        assert!(!saves.join("world-empty").exists());
    }

    #[test]
    fn parallel_worlds_are_all_installed_and_names_do_not_collide() {
        let root = test_directory("save-multiple");
        let saves_dir = root.join("saves");
        let existing_world = saves_dir.join("World A");
        std::fs::create_dir_all(&existing_world).unwrap();
        std::fs::write(existing_world.join("existing.txt"), b"keep").unwrap();
        let archive_path = saves_dir.join("World Bundle.zip");
        write_test_zip(
            &archive_path,
            &[
                ("bundle/World A/level.dat", b"a"),
                ("bundle/World A/region/r.0.0.mca", b"region-a"),
                ("bundle/World B/level.dat", b"b"),
                ("bundle/World B/region/r.0.0.mca", b"region-b"),
            ],
        );

        let outcome = install_save_archive(
            &archive_path,
            &saves_dir,
            "save-test",
            &mut ModpackExtractionBudget::default(),
        )
        .unwrap();
        let SaveArchiveInstallOutcome::Installed(worlds) = outcome else {
            panic!("并列世界应全部安装");
        };
        assert_eq!(worlds.len(), 2);
        assert!(saves_dir.join("World A-1").join("level.dat").exists());
        assert!(saves_dir.join("World B").join("level.dat").exists());
        assert_eq!(
            std::fs::read(existing_world.join("existing.txt")).unwrap(),
            b"keep"
        );
        assert!(!archive_path.exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ambiguous_nested_worlds_keep_original_zip() {
        let root = test_directory("save-ambiguous");
        let saves_dir = root.join("saves");
        std::fs::create_dir_all(&saves_dir).unwrap();
        let archive_path = saves_dir.join("Ambiguous.zip");
        write_test_zip(
            &archive_path,
            &[("level.dat", b"root"), ("nested/level.dat", b"nested")],
        );

        let outcome = install_save_archive(
            &archive_path,
            &saves_dir,
            "save-test",
            &mut ModpackExtractionBudget::default(),
        )
        .unwrap();
        assert!(matches!(outcome, SaveArchiveInstallOutcome::Ambiguous(_)));
        assert!(archive_path.exists());
        assert!(!saves_dir.join("Ambiguous").exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn save_and_overrides_validation_observe_install_cancellation() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("overrides/options.txt", options).unwrap();
        writer.write_all(b"test").unwrap();
        let data = writer.finish().unwrap().into_inner();
        let mut archive = zip::ZipArchive::new(Cursor::new(data)).unwrap();
        let cancel_name = format!("override-validation-cancel-{}", std::process::id());
        let flag = crate::instance::try_register_cancel(&cancel_name).unwrap();
        flag.store(true, std::sync::atomic::Ordering::Relaxed);

        let error = validate_modpack_archive_cancelable(&mut archive, &cancel_name).unwrap_err();
        assert_eq!(error, "用户取消安装");

        crate::instance::unregister_cancel(&cancel_name);
    }

    #[test]
    fn loader_failure_stops_current_and_late_download_managers_and_preserves_failure() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cancel_name = format!("loader-abort-test-{nonce}");
        crate::instance::try_register_cancel(&cancel_name).unwrap();

        let current = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let _current_registration = register_download_manager(&cancel_name, &current);
        crate::instance::abort_install_task(&cancel_name, "Loader HTTP 503").unwrap();
        assert!(crate::instance::is_cancelled(&cancel_name));

        let late = DownloadManager::with_options(DownloadEngineOptions::default()).unwrap();
        let _late_registration = register_download_manager(&cancel_name, &late);
        for (index, manager) in [&current, &late].into_iter().enumerate() {
            let request = DownloadRequest::new(
                format!("loader-abort-{index}"),
                vec![DownloadCandidate::new("http://127.0.0.1:9/unreachable")],
                std::env::temp_dir().join(format!("oaoi-loader-abort-{nonce}-{index}.bin")),
            );
            assert!(manager
                .download_one(request, |_| {})
                .unwrap_err()
                .contains("cancelled"));
        }

        assert!(crate::instance::is_cancelled(&cancel_name));
        assert_eq!(
            crate::instance::install_stop_reason(&cancel_name),
            Some(crate::instance::InstallStopReason::Failed(
                "Loader HTTP 503".to_string()
            ))
        );
        crate::instance::unregister_cancel(&cancel_name);
    }
}
